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

\echo '== C3 period rollover: daily/weekly/monthly caps reset at the end of each period =='
begin;
  do $$
  declare
    t    constant uuid := '00000000-0000-0000-0000-000000000000';
    root constant uuid := (select id from core.org_units where tenant_id = '00000000-0000-0000-0000-000000000000' and parent_id is null);
    p    text;
    len  interval;
    due  uuid;
    live uuid;
    old  timestamptz;
    h    uuid;
    n    int := 0;
  begin
    foreach p in array array['daily', 'weekly', 'monthly'] loop
      n    := n + 1;
      len  := case p when 'daily' then interval '1 day' when 'weekly' then interval '7 days' else interval '1 month' end;
      due  := ('b0d0e000-0000-0000-0000-0000000001' || n || '1')::uuid;
      live := ('b0d0e000-0000-0000-0000-0000000001' || n || '2')::uuid;
      old  := now() - len - interval '1 minute';
      insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
        (t, due,  root, 1, 'Due '  || p, false, 't'),
        (t, live, root, 1, 'Live ' || p, false, 't');
      -- both caps are exhausted; only `due` has reached the end of its period.
      insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,period,enforcement,spent_amount,period_started_at,modified_by) values
        (t, due,  due,  1, p::governance.budget_period, 'hard', 1, old, 't'),
        (t, live, live, 1, p::governance.budget_period, 'hard', 1, now() - len + interval '1 minute', 't');

      -- the reserve itself starts the new period: spent resets, the window advances by one period.
      h := public.budget_reserve(t, due, 0.25);
      if (select spent_amount from governance.nodes where id = due) <> 0
         or (select reserved_amount from governance.nodes where id = due) <> 0.25 then
        raise exception 'FAIL: % cap did not reset at the end of its period', p; end if;
      if (select period_started_at from governance.nodes where id = due) <> old + len then
        raise exception 'FAIL: % period did not advance by one period (% → %)', p, old,
          (select period_started_at from governance.nodes where id = due); end if;

      -- the closed period's spend stays readable.
      if (select count(*) from governance.node_periods where node_id = due) <> 1
         or not exists (select 1 from governance.node_periods
                         where node_id = due and period = p::governance.budget_period
                           and period_started_at = old and period_ended_at = old + len
                           and spent_amount = 1 and cap_amount = 1) then
        raise exception 'FAIL: % closed period was not archived with its spend', p; end if;

      -- exactly one audit row per node per reset.
      if (select count(*) from audit.audit_events
           where tenant_id = t and action = 'budget.period_reset' and target_id = due
             and target_type = 'budget_node' and (data ->> 'spent_amount')::numeric = 1
             and (data ->> 'period_started_at')::timestamptz = old + len) <> 1 then
        raise exception 'FAIL: % reset did not write exactly one budget.period_reset audit row', p; end if;

      -- a period that has not ended keeps its spend and still refuses.
      begin
        perform public.budget_reserve(t, live, 0.25);
        raise exception 'FAIL: % cap reset before its period ended', p;
      exception when check_violation then null; end;
      if (select spent_amount from governance.nodes where id = live) <> 1
         or exists (select 1 from governance.node_periods where node_id = live) then
        raise exception 'FAIL: % live period was archived early', p; end if;
    end loop;

    raise notice 'C3 daily/weekly/monthly caps reset each period ✓';
  end $$;
rollback;
\echo 'BUDGET PERIOD ROLLOVER TEST PASSED'

\echo '== C3 period rollover: skipped periods, idempotent sweep, spend committed across the boundary =='
begin;
  do $$
  declare
    t     constant uuid := '00000000-0000-0000-0000-000000000000';
    root  constant uuid := (select id from core.org_units where tenant_id = '00000000-0000-0000-0000-000000000000' and parent_id is null);
    gap   constant uuid := 'b0d0e000-0000-0000-0000-000000000141';
    swept constant uuid := 'b0d0e000-0000-0000-0000-000000000142';
    held  constant uuid := 'b0d0e000-0000-0000-0000-000000000143';
    old   timestamptz := now() - interval '3 days 12 hours';
    h     uuid;
    rolled int;
  begin
    insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
      (t, gap,   root, 1, 'Gap',   false, 't'),
      (t, swept, root, 1, 'Swept', false, 't'),
      (t, held,  root, 1, 'Held',  false, 't');
    insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,period,enforcement,spent_amount,period_started_at,modified_by) values
      (t, gap,   gap,   1, 'daily', 'hard', 0.7, old, 't'),
      (t, swept, swept, 1, 'daily', 'hard', 0.6, old, 't'),
      (t, held,  held,  1, 'daily', 'hard', 0,   now() - interval '1 hour', 't');

    -- several idle periods: the window lands on the current one, and one closed period is archived.
    perform public.budget_reserve(t, gap, 0.1);
    if (select period_started_at from governance.nodes where id = gap) <> old + interval '3 days' then
      raise exception 'FAIL: window did not land on the current period (%)',
        (select period_started_at from governance.nodes where id = gap); end if;
    if (select count(*) from governance.node_periods where node_id = gap) <> 1
       or (select period_ended_at from governance.node_periods where node_id = gap) <> old + interval '1 day' then
      raise exception 'FAIL: skipped periods were not archived as one closed period'; end if;

    -- the sweep resets due nodes with no reserve, and running it again changes nothing.
    rolled := public.budget_roll_due(t);
    if rolled < 1 or (select spent_amount from governance.nodes where id = swept) <> 0 then
      raise exception 'FAIL: sweep did not reset a due node (rolled %)', rolled; end if;
    rolled := public.budget_roll_due(t);
    if rolled <> 0 then
      raise exception 'FAIL: a second sweep reset % node(s) again', rolled; end if;
    if (select count(*) from governance.node_periods where node_id = swept) <> 1
       or (select count(*) from audit.audit_events where action = 'budget.period_reset' and target_id = swept) <> 1 then
      raise exception 'FAIL: repeated sweeps archived/audited a node more than once'; end if;

    -- a hold reserved in one period and committed in the next: the closed period keeps what was
    -- spent in it, the commit lands in the period it settles in, and nothing is lost.
    h := public.budget_reserve(t, held, 0.5);
    update governance.nodes set spent_amount = 0.2, period_started_at = now() - interval '1 day 1 minute' where id = held;
    perform public.budget_commit(t, h, 0.3);
    if (select spent_amount from governance.node_periods where node_id = held) <> 0.2
       or (select spent_amount from governance.nodes where id = held) <> 0.3
       or (select reserved_amount from governance.nodes where id = held) <> 0 then
      raise exception 'FAIL: spend committed across the boundary was misplaced (closed %, current %)',
        (select spent_amount from governance.node_periods where node_id = held),
        (select spent_amount from governance.nodes where id = held); end if;

    -- the budget tree shows the current period window.
    if (select period_started_at from governance.budget_tree_for_tenant where id = gap) <> old + interval '3 days'
       or (select period_ends_at from governance.budget_tree_for_tenant where id = gap) <> old + interval '4 days' then
      raise exception 'FAIL: budget tree does not show the current period window'; end if;

    raise notice 'C3 rollover: skipped periods, idempotent sweep, cross-boundary commit ✓';
  end $$;
rollback;
\echo 'BUDGET PERIOD SWEEP TEST PASSED'

\echo '== C3 period rollover under concurrency: one reset per period, no spend lost =='
-- Two real sessions (dblink) race across the boundary: the second must wait on the path lock and
-- see the period the first one started, never reset it a second time. Fixtures are committed so
-- both sessions see them; they are removed before and after (triggers off: the audit ledger is
-- append-only, so its rows for these test nodes can only be removed that way).
select not exists (select 1 from pg_extension where extname = 'dblink') as made_dblink \gset
create extension if not exists dblink with schema extensions;
\set cleanup 'set session_replication_role = replica; delete from audit.audit_events where target_id in (''b0d0e000-0000-0000-0000-000000000151'',''b0d0e000-0000-0000-0000-000000000152''); delete from governance.node_periods where node_id in (''b0d0e000-0000-0000-0000-000000000151'',''b0d0e000-0000-0000-0000-000000000152''); delete from public.budget_holds where budget_node_id = ''b0d0e000-0000-0000-0000-000000000152''; delete from governance.nodes where id in (''b0d0e000-0000-0000-0000-000000000151'',''b0d0e000-0000-0000-0000-000000000152''); delete from core.org_units where id in (''b0d0e000-0000-0000-0000-000000000152'',''b0d0e000-0000-0000-0000-000000000151''); set session_replication_role = origin;'
:cleanup
insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000151',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'RaceOrg',false,'t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000152','b0d0e000-0000-0000-0000-000000000151',3,'RaceUser',true,'t');
-- org: $1 daily hard cap, exhausted, its period ended a minute ago. user: uncapped, same window.
insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,period,enforcement,spent_amount,period_started_at,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000151','b0d0e000-0000-0000-0000-000000000151',1,'daily','hard',1,now() - interval '1 day 1 minute','t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000152','b0d0e000-0000-0000-0000-000000000152',null,'daily','hard',0,now() - interval '1 day 1 minute','t');
do $$
declare
  org     constant uuid := 'b0d0e000-0000-0000-0000-000000000151';
  conn    constant text := format('dbname=%s user=%s', current_database(), current_user);
  reserve constant text := 'select public.budget_reserve(''00000000-0000-0000-0000-000000000000'',''b0d0e000-0000-0000-0000-000000000152'',%s)::text';
  old     timestamptz := (select period_started_at from governance.nodes where id = 'b0d0e000-0000-0000-0000-000000000151');
  ha      uuid;
  hb      text;
begin
  perform extensions.dblink_connect('race_a', conn);
  perform extensions.dblink_connect('race_b', conn);

  -- 1. two reserves across the boundary: A resets and holds the lock, B waits, then reserves in
  --    the period A started.
  perform * from extensions.dblink('race_a', 'begin') as x(s text);
  select h::uuid into ha from extensions.dblink('race_a', format(reserve, '0.5')) as x(h text);
  perform extensions.dblink_send_query('race_b', format(reserve, '0.4'));
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('race_b') = 0 then
    raise exception 'FAIL: a concurrent reserve did not wait for the path lock'; end if;
  perform * from extensions.dblink('race_a', 'commit') as x(s text);
  select h into hb from extensions.dblink_get_result('race_b') as x(h text);
  perform * from extensions.dblink_get_result('race_b') as x(h text);
  if hb is null then raise exception 'FAIL: the waiting reserve was refused after the reset'; end if;

  if (select count(*) from governance.node_periods where node_id = org) <> 1
     or (select count(*) from audit.audit_events where action = 'budget.period_reset' and target_id = org) <> 1 then
    raise exception 'FAIL: concurrent reserves reset the period more than once'; end if;
  if (select period_started_at from governance.nodes where id = org) <> old + interval '1 day'
     or (select spent_amount from governance.nodes where id = org) <> 0
     or (select reserved_amount from governance.nodes where id = org) <> 0.9 then
    raise exception 'FAIL: concurrent reserves left the node inconsistent (start %, spent %, reserved %)',
      (select period_started_at from governance.nodes where id = org),
      (select spent_amount from governance.nodes where id = org),
      (select reserved_amount from governance.nodes where id = org); end if;

  -- 2. a commit racing a reserve across the next boundary: every dollar is in exactly one period.
  perform * from extensions.dblink('race_b', 'update governance.nodes set period_started_at = now() - interval ''1 day 30 seconds'' where id in (''b0d0e000-0000-0000-0000-000000000151'',''b0d0e000-0000-0000-0000-000000000152'')') as x(s text);
  perform * from extensions.dblink('race_a', 'begin') as x(s text);
  perform * from extensions.dblink('race_a', format('select public.budget_commit(''00000000-0000-0000-0000-000000000000'',%L,0.3)::text', ha)) as x(r text);
  perform extensions.dblink_send_query('race_b', format(reserve, '0.1'));
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('race_b') = 0 then
    raise exception 'FAIL: a reserve did not wait for a concurrent commit'; end if;
  perform * from extensions.dblink('race_a', 'commit') as x(s text);
  select h into hb from extensions.dblink_get_result('race_b') as x(h text);
  perform * from extensions.dblink_get_result('race_b') as x(h text);

  if (select count(*) from governance.node_periods where node_id = org) <> 2
     or (select count(*) from audit.audit_events where action = 'budget.period_reset' and target_id = org) <> 2 then
    raise exception 'FAIL: a racing commit and reserve reset the period more than once'; end if;
  if (select sum(spent_amount) from governance.node_periods where node_id = org)
     + (select spent_amount from governance.nodes where id = org) <> 1.3 then
    raise exception 'FAIL: spend was lost across a concurrent reset (closed %, current %)',
      (select sum(spent_amount) from governance.node_periods where node_id = org),
      (select spent_amount from governance.nodes where id = org); end if;
  if (select reserved_amount from governance.nodes where id = org) <> 0.5 then
    raise exception 'FAIL: reservations drifted across a concurrent reset (reserved %)',
      (select reserved_amount from governance.nodes where id = org); end if;

  perform extensions.dblink_disconnect('race_a');
  perform extensions.dblink_disconnect('race_b');
  raise notice 'C3 concurrent rollover: one reset per period, no spend lost ✓';
end $$;
:cleanup
\if :made_dblink
  drop extension dblink;
\endif
\echo 'BUDGET PERIOD CONCURRENCY TEST PASSED'

\echo '== C3 period rollover: a commit and a reserve on one path never deadlock when only part of it is due =='
-- Node A (lower id, monthly, mid-period) is the parent of node B (higher id, daily, period ended).
-- A reserve takes the path locks in id order, so it can hold A while it waits on B; a commit over
-- the same path must take the path locks in the same order, so the two queue instead of deadlocking, and
-- the commit's spend and the hold's settlement are both recorded. Fixtures are committed so both
-- sessions see them (removed before and after, as above).
select not exists (select 1 from pg_extension where extname = 'dblink') as made_dblink \gset
create extension if not exists dblink with schema extensions;
\set cleanup 'set session_replication_role = replica; delete from audit.audit_events where target_id in (''b0d0e000-0000-0000-0000-000000000161'',''b0d0e000-0000-0000-0000-000000000162''); delete from governance.node_periods where node_id in (''b0d0e000-0000-0000-0000-000000000161'',''b0d0e000-0000-0000-0000-000000000162''); delete from public.budget_holds where budget_node_id = ''b0d0e000-0000-0000-0000-000000000162''; delete from governance.nodes where id in (''b0d0e000-0000-0000-0000-000000000161'',''b0d0e000-0000-0000-0000-000000000162''); delete from core.org_units where id in (''b0d0e000-0000-0000-0000-000000000162'',''b0d0e000-0000-0000-0000-000000000161''); set session_replication_role = origin;'
:cleanup
insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000161',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'OrderOrg',false,'t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000162','b0d0e000-0000-0000-0000-000000000161',3,'OrderUser',true,'t');
insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,period,enforcement,spent_amount,period_started_at,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000161','b0d0e000-0000-0000-0000-000000000161',10,'monthly','hard',0,now() - interval '1 day','t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000162','b0d0e000-0000-0000-0000-000000000162',10,'daily','hard',0,now() - interval '1 hour','t');
select public.budget_reserve('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000162',1.25) is not null as reserved \gset
-- only B's period has ended by the time the hold is committed.
update governance.nodes set period_started_at = now() - interval '1 day 1 minute' where id = 'b0d0e000-0000-0000-0000-000000000162';
do $$
declare
  a      constant uuid := 'b0d0e000-0000-0000-0000-000000000161';
  b      constant uuid := 'b0d0e000-0000-0000-0000-000000000162';
  hold   constant uuid := (select id from public.budget_holds where budget_node_id = 'b0d0e000-0000-0000-0000-000000000162' and status = 'active');
  conn   constant text := format('dbname=%s user=%s', current_database(), current_user);
  r_err  text;
  c_err  text;
begin
  perform extensions.dblink_connect('order_r', conn);
  perform extensions.dblink_connect('order_c', conn);

  -- R is a reserve part-way through its id-ordered path lock: it holds every node on the path
  -- below B (A among them) and has not reached B yet.
  perform * from extensions.dblink('order_r', 'begin') as x(s text);
  perform * from extensions.dblink('order_r', format(
    'select 1::text from governance.nodes where id = any(%L::uuid[]) and id < %L order by id for update',
    (select path_node_ids from public.budget_holds where id = hold), b)) as x(s text);
  -- C commits the hold over the same path and has to wait for R.
  perform extensions.dblink_send_query('order_c', format(
    'select public.budget_commit(''00000000-0000-0000-0000-000000000000'',%L,0.5)::text', hold));
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('order_c') = 0 then
    raise exception 'FAIL: a commit did not wait for a path lock held by a reserve'; end if;
  -- R goes on to B. Holding B while waiting on A would deadlock C against R here.
  perform extensions.dblink_send_query('order_r', format(
    'select public.budget_reserve(''00000000-0000-0000-0000-000000000000'',%L,0.1)::text', b));
  perform * from extensions.dblink_get_result('order_r', false) as x(h text);
  r_err := extensions.dblink_error_message('order_r');
  perform * from extensions.dblink_get_result('order_r', false) as x(h text);
  perform * from extensions.dblink('order_r', 'commit') as x(s text);
  perform * from extensions.dblink_get_result('order_c', false) as x(h text);
  c_err := extensions.dblink_error_message('order_c');
  perform * from extensions.dblink_get_result('order_c', false) as x(h text);
  perform extensions.dblink_disconnect('order_r');
  perform extensions.dblink_disconnect('order_c');

  if r_err <> 'OK' or c_err <> 'OK' then
    raise exception 'FAIL: a commit and a reserve on one path did not both complete (reserve: %, commit: %)',
      r_err, c_err; end if;
  if (select status from public.budget_holds where id = hold) <> 'committed' then
    raise exception 'FAIL: the hold was not settled (status %)',
      (select status from public.budget_holds where id = hold); end if;
  if (select spent_amount from governance.nodes where id = a) <> 0.5
     or (select spent_amount from governance.nodes where id = b) <> 0.5 then
    raise exception 'FAIL: committed spend was not recorded on the path (A %, B %)',
      (select spent_amount from governance.nodes where id = a),
      (select spent_amount from governance.nodes where id = b); end if;
  if (select reserved_amount from governance.nodes where id = a) <> 0.1
     or (select reserved_amount from governance.nodes where id = b) <> 0.1 then
    raise exception 'FAIL: reservations drifted (A %, B %)',
      (select reserved_amount from governance.nodes where id = a),
      (select reserved_amount from governance.nodes where id = b); end if;
  if (select count(*) from governance.node_periods where node_id = b) <> 1
     or exists (select 1 from governance.node_periods where node_id = a) then
    raise exception 'FAIL: the wrong periods were closed'; end if;

  raise notice 'C3 commit and reserve on a partly-due path: same lock order, no deadlock ✓';
end $$;
:cleanup
\if :made_dblink
  drop extension dblink;
\endif
\echo 'BUDGET PERIOD LOCK ORDER TEST PASSED'

\echo '== C3 period rollover: racing rollovers and commits close a period once and keep every dollar =='
-- Two sessions start the new period on the same due node at once — directly, then through two
-- commits: the second waits for the first, then finds the period already started. Exactly one
-- closed period and one budget.period_reset row result, and archived + current spend is every
-- dollar committed. Fixtures are committed so both sessions see them (removed before and after).
select not exists (select 1 from pg_extension where extname = 'dblink') as made_dblink \gset
create extension if not exists dblink with schema extensions;
\set cleanup 'set session_replication_role = replica; delete from audit.audit_events where target_id in (''b0d0e000-0000-0000-0000-000000000171'',''b0d0e000-0000-0000-0000-000000000172''); delete from governance.node_periods where node_id in (''b0d0e000-0000-0000-0000-000000000171'',''b0d0e000-0000-0000-0000-000000000172''); delete from public.budget_holds where budget_node_id = ''b0d0e000-0000-0000-0000-000000000172''; delete from governance.nodes where id in (''b0d0e000-0000-0000-0000-000000000171'',''b0d0e000-0000-0000-0000-000000000172''); delete from core.org_units where id in (''b0d0e000-0000-0000-0000-000000000172'',''b0d0e000-0000-0000-0000-000000000171''); set session_replication_role = origin;'
:cleanup
insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000171',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'RollOrg',false,'t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000172','b0d0e000-0000-0000-0000-000000000171',3,'RollUser',true,'t');
insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,period,enforcement,spent_amount,period_started_at,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000171','b0d0e000-0000-0000-0000-000000000171',10,'daily','hard',0.4,now() - interval '1 day 1 minute','t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000172','b0d0e000-0000-0000-0000-000000000172',null,'monthly','hard',0,now() - interval '1 hour','t');
do $$
declare
  org    constant uuid := 'b0d0e000-0000-0000-0000-000000000171';
  conn   constant text := format('dbname=%s user=%s', current_database(), current_user);
  roll   constant text := 'select governance.roll_budget_periods(''00000000-0000-0000-0000-000000000000'',array[''b0d0e000-0000-0000-0000-000000000171''::uuid])::text';
  commit_sql constant text := 'select public.budget_commit(''00000000-0000-0000-0000-000000000000'',%L,%s)::text';
  rolled text;
  h1     uuid;
  h2     uuid;
begin
  perform extensions.dblink_connect('roll_x', conn);
  perform extensions.dblink_connect('roll_y', conn);

  -- 1. two rollovers of the same due node.
  perform * from extensions.dblink('roll_x', 'begin') as x(s text);
  perform * from extensions.dblink('roll_x', roll) as x(n text);
  perform extensions.dblink_send_query('roll_y', roll);
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('roll_y') = 0 then
    raise exception 'FAIL: a concurrent rollover did not wait for the node lock'; end if;
  perform * from extensions.dblink('roll_x', 'commit') as x(s text);
  select n into rolled from extensions.dblink_get_result('roll_y') as x(n text);
  perform * from extensions.dblink_get_result('roll_y') as x(n text);
  if rolled <> '0'
     or (select count(*) from governance.node_periods where node_id = org) <> 1
     or (select count(*) from audit.audit_events where action = 'budget.period_reset' and target_id = org) <> 1
     or (select spent_amount from governance.node_periods where node_id = org) <> 0.4
     or (select spent_amount from governance.nodes where id = org) <> 0 then
    raise exception 'FAIL: concurrent rollovers closed the period more than once (second rolled %, periods %, archived %)',
      rolled, (select count(*) from governance.node_periods where node_id = org),
      (select sum(spent_amount) from governance.node_periods where node_id = org); end if;

  -- 2. two commits racing across the next boundary.
  -- (holds are taken in a session of their own: this block's transaction must not hold path locks)
  select h::uuid into h1 from extensions.dblink('roll_y', 'select public.budget_reserve(''00000000-0000-0000-0000-000000000000'',''b0d0e000-0000-0000-0000-000000000172'',1)::text') as x(h text);
  select h::uuid into h2 from extensions.dblink('roll_y', 'select public.budget_reserve(''00000000-0000-0000-0000-000000000000'',''b0d0e000-0000-0000-0000-000000000172'',1)::text') as x(h text);
  perform * from extensions.dblink('roll_y', 'update governance.nodes set spent_amount = 0.6, period_started_at = now() - interval ''1 day 30 seconds'' where id = ''b0d0e000-0000-0000-0000-000000000171''') as x(s text);
  perform * from extensions.dblink('roll_x', 'begin') as x(s text);
  perform * from extensions.dblink('roll_x', format(commit_sql, h1, '0.3')) as x(r text);
  perform extensions.dblink_send_query('roll_y', format(commit_sql, h2, '0.2'));
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('roll_y') = 0 then
    raise exception 'FAIL: a concurrent commit did not wait for the path lock'; end if;
  perform * from extensions.dblink('roll_x', 'commit') as x(s text);
  perform * from extensions.dblink_get_result('roll_y') as x(r text);
  perform * from extensions.dblink_get_result('roll_y') as x(r text);

  perform extensions.dblink_disconnect('roll_x');
  perform extensions.dblink_disconnect('roll_y');

  if (select count(*) from governance.node_periods where node_id = org) <> 2
     or (select count(*) from audit.audit_events where action = 'budget.period_reset' and target_id = org) <> 2 then
    raise exception 'FAIL: racing commits closed the period more than once'; end if;
  if (select sum(spent_amount) from governance.node_periods where node_id = org) <> 1.0
     or (select spent_amount from governance.nodes where id = org) <> 0.5
     or (select reserved_amount from governance.nodes where id = org) <> 0 then
    raise exception 'FAIL: racing commits lost or double-counted spend (archived %, current %, reserved %)',
      (select sum(spent_amount) from governance.node_periods where node_id = org),
      (select spent_amount from governance.nodes where id = org),
      (select reserved_amount from governance.nodes where id = org); end if;

  raise notice 'C3 racing rollovers and commits: one closed period, every dollar kept ✓';
end $$;
:cleanup
\if :made_dblink
  drop extension dblink;
\endif
\echo 'BUDGET PERIOD ROLLOVER RACE TEST PASSED'

\echo '== C3 hold expiry: an unsettled hold lapses and its headroom comes back =='
begin;
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000181',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'TtlOrg',false,'t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000182','b0d0e000-0000-0000-0000-000000000181',3,'TtlUser',true,'t');
  insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000181','b0d0e000-0000-0000-0000-000000000181',1,'hard','t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000182','b0d0e000-0000-0000-0000-000000000182',null,'hard','t');
  do $$
  declare
    t     constant uuid := '00000000-0000-0000-0000-000000000000';
    org   constant uuid := 'b0d0e000-0000-0000-0000-000000000181';
    usr   constant uuid := 'b0d0e000-0000-0000-0000-000000000182';
    h1    uuid;
    h2    uuid;
    h3    uuid;
    hx    uuid;
    n     int;
  begin
    -- every hold is given an expiry.
    h1 := public.budget_reserve(t, usr, 0.6);
    if (select expires_at from public.budget_holds where id = h1) <= now() then
      raise exception 'FAIL: a new hold has no future expiry'; end if;

    -- reserve, no commit, the hold lapses: the sweep expires it and frees it on every path node.
    update public.budget_holds set expires_at = now() - interval '1 second' where id = h1;
    n := public.budget_expire_holds(t);
    if n < 1 or (select status from public.budget_holds where id = h1) <> 'expired' then
      raise exception 'FAIL: the sweep did not expire a lapsed hold (expired %)', n; end if;
    if (select reserved_amount from governance.nodes where id = org) <> 0
       or (select reserved_amount from governance.nodes where id = usr) <> 0 then
      raise exception 'FAIL: an expired hold still holds headroom (org reserved %)',
        (select reserved_amount from governance.nodes where id = org); end if;
    if public.budget_expire_holds(t) <> 0 then
      raise exception 'FAIL: a second sweep expired holds again'; end if;

    -- a commit that arrives after its hold expired records the spend once and frees nothing twice:
    -- another live hold on the path keeps its reserve through the late commit.
    hx := public.budget_reserve(t, usr, 0.3);
    perform public.budget_commit(t, h1, 0.2);
    perform public.budget_commit(t, h1, 0.2);
    perform public.budget_release(t, h1);
    if (select spent_amount from governance.nodes where id = org) <> 0.2
       or (select reserved_amount from governance.nodes where id = org) <> 0.3
       or (select reserved_amount from governance.nodes where id = usr) <> 0.3
       or (select status from public.budget_holds where id = h1) <> 'committed' then
      raise exception 'FAIL: a late commit was lost, counted twice or freed a live hold (spent %, reserved %, status %)',
        (select spent_amount from governance.nodes where id = org),
        (select reserved_amount from governance.nodes where id = org),
        (select status from public.budget_holds where id = h1); end if;
    perform public.budget_release(t, hx);

    -- a reserve frees lapsed holds on its path before it checks headroom, without the sweep.
    h2 := public.budget_reserve(t, usr, 0.7);
    update public.budget_holds set expires_at = now() - interval '1 second' where id = h2;
    h3 := public.budget_reserve(t, usr, 0.7);
    if (select status from public.budget_holds where id = h2) <> 'expired'
       or (select reserved_amount from governance.nodes where id = org) <> 0.7 then
      raise exception 'FAIL: a reserve did not free a lapsed hold on its path (reserved %)',
        (select reserved_amount from governance.nodes where id = org); end if;

    -- what every node holds in reserve is what its active holds add up to.
    if exists (select 1 from governance.nodes n where n.id in (org, usr)
                 and n.reserved_amount <> coalesce((select sum(h.amount) from public.budget_holds h
                   where h.tenant_id = t and h.status = 'active' and n.id = any(h.path_node_ids)), 0)) then
      raise exception 'FAIL: a node reserves more or less than its active holds'; end if;

    raise notice 'C3 hold expiry: sweep, late commit, expiry inside reserve ✓';
  end $$;
rollback;
\echo 'BUDGET HOLD EXPIRY TEST PASSED'

\echo '== C3 hold expiry under concurrency: a hold being settled is never freed twice =='
-- Session A holds a lapsed hold as a commit would (its row locked). The sweep and a reserve on the
-- same path must neither wait for A nor free that hold; A's commit then settles it exactly once.
-- Fixtures are committed so every session sees them (removed before and after).
select not exists (select 1 from pg_extension where extname = 'dblink') as made_dblink \gset
create extension if not exists dblink with schema extensions;
\set cleanup 'set session_replication_role = replica; delete from public.budget_holds where budget_node_id = ''b0d0e000-0000-0000-0000-000000000192''; delete from governance.nodes where id in (''b0d0e000-0000-0000-0000-000000000191'',''b0d0e000-0000-0000-0000-000000000192''); delete from core.org_units where id in (''b0d0e000-0000-0000-0000-000000000192'',''b0d0e000-0000-0000-0000-000000000191''); set session_replication_role = origin;'
:cleanup
insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000191',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'TtlRaceOrg',false,'t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000192','b0d0e000-0000-0000-0000-000000000191',3,'TtlRaceUser',true,'t');
insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000191','b0d0e000-0000-0000-0000-000000000191',10,'hard','t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-000000000192','b0d0e000-0000-0000-0000-000000000192',null,'hard','t');
do $$
declare
  org     constant uuid := 'b0d0e000-0000-0000-0000-000000000191';
  conn    constant text := format('dbname=%s user=%s', current_database(), current_user);
  reserve constant text := 'select public.budget_reserve(''00000000-0000-0000-0000-000000000000'',''b0d0e000-0000-0000-0000-000000000192'',%s)::text';
  sweep   constant text := 'select public.budget_expire_holds(''00000000-0000-0000-0000-000000000000'')::text';
  h1      uuid;
  h2      uuid;
  r       text;
begin
  perform extensions.dblink_connect('ttl_a', conn);
  perform extensions.dblink_connect('ttl_b', conn);

  select h::uuid into h1 from extensions.dblink('ttl_b', format(reserve, '1')) as x(h text);
  select h::uuid into h2 from extensions.dblink('ttl_b', format(reserve, '2')) as x(h text);
  perform * from extensions.dblink('ttl_b', format('update public.budget_holds set expires_at = now() - interval ''1 second'' where id = %L', h1)) as x(s text);

  -- A is settling h1: its row is locked.
  perform * from extensions.dblink('ttl_a', 'begin') as x(s text);
  perform * from extensions.dblink('ttl_a', format('select id::text from public.budget_holds where id = %L for update', h1)) as x(s text);

  -- the sweep skips the hold A holds, at once.
  perform extensions.dblink_send_query('ttl_b', sweep);
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('ttl_b') <> 0 then
    raise exception 'FAIL: the sweep waited on a hold that is being settled'; end if;
  select x.r into r from extensions.dblink_get_result('ttl_b') as x(r text);
  perform * from extensions.dblink_get_result('ttl_b') as x(r text);
  if r <> '0' then raise exception 'FAIL: the sweep expired a hold that is being settled'; end if;

  -- so does a reserve on the same path.
  perform extensions.dblink_send_query('ttl_b', format(reserve, '3'));
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('ttl_b') <> 0 then
    raise exception 'FAIL: a reserve waited on a hold that is being settled'; end if;
  perform * from extensions.dblink_get_result('ttl_b') as x(h text);
  perform * from extensions.dblink_get_result('ttl_b') as x(h text);

  -- A commits h1; nothing frees it again afterwards.
  perform * from extensions.dblink('ttl_a', format('select public.budget_commit(''00000000-0000-0000-0000-000000000000'',%L,0.5)::text', h1)) as x(s text);
  perform * from extensions.dblink('ttl_a', 'commit') as x(s text);
  select x.r into r from extensions.dblink('ttl_b', sweep) as x(r text);

  perform extensions.dblink_disconnect('ttl_a');
  perform extensions.dblink_disconnect('ttl_b');

  if r <> '0'
     or (select status from public.budget_holds where id = h1) <> 'committed'
     or (select spent_amount from governance.nodes where id = org) <> 0.5
     or (select reserved_amount from governance.nodes where id = org) <> 5 then
    raise exception 'FAIL: a hold being settled was freed twice (status %, spent %, reserved %)',
      (select status from public.budget_holds where id = h1),
      (select spent_amount from governance.nodes where id = org),
      (select reserved_amount from governance.nodes where id = org); end if;

  raise notice 'C3 hold expiry under concurrency: settled once, never freed twice ✓';
end $$;
:cleanup
\if :made_dblink
  drop extension dblink;
\endif
\echo 'BUDGET HOLD EXPIRY CONCURRENCY TEST PASSED'

\echo '== C3 hold expiry under concurrency: a hold committed while the sweep waits for its path is not freed again =='
-- The sweep picks the lapsed holds, then waits for the path lock. Session A holds that lock and
-- commits one of those holds meanwhile; once the sweep gets the lock it must leave that hold alone.
select not exists (select 1 from pg_extension where extname = 'dblink') as made_dblink \gset
create extension if not exists dblink with schema extensions;
\set cleanup 'set session_replication_role = replica; delete from public.budget_holds where budget_node_id = ''b0d0e000-0000-0000-0000-0000000001a2''; delete from governance.nodes where id in (''b0d0e000-0000-0000-0000-0000000001a1'',''b0d0e000-0000-0000-0000-0000000001a2''); delete from core.org_units where id in (''b0d0e000-0000-0000-0000-0000000001a2'',''b0d0e000-0000-0000-0000-0000000001a1''); set session_replication_role = origin;'
:cleanup
insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001a1',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'TtlSnapOrg',false,'t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001a2','b0d0e000-0000-0000-0000-0000000001a1',3,'TtlSnapUser',true,'t');
insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001a1','b0d0e000-0000-0000-0000-0000000001a1',10,'hard','t'),
  ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001a2','b0d0e000-0000-0000-0000-0000000001a2',null,'hard','t');
do $$
declare
  org     constant uuid := 'b0d0e000-0000-0000-0000-0000000001a1';
  conn    constant text := format('dbname=%s user=%s', current_database(), current_user);
  reserve constant text := 'select public.budget_reserve(''00000000-0000-0000-0000-000000000000'',''b0d0e000-0000-0000-0000-0000000001a2'',%s)::text';
  h1      uuid;
  h2      uuid;
  r       text;
begin
  perform extensions.dblink_connect('snap_a', conn);
  perform extensions.dblink_connect('snap_b', conn);

  select h::uuid into h1 from extensions.dblink('snap_b', format(reserve, '1')) as x(h text);
  select h::uuid into h2 from extensions.dblink('snap_b', format(reserve, '2')) as x(h text);
  perform * from extensions.dblink('snap_b', format('update public.budget_holds set expires_at = now() - interval ''1 second'' where id = %L', h1)) as x(s text);

  -- A holds the path lock (every node of h1's path, in id order, as commit takes it).
  perform * from extensions.dblink('snap_a', 'begin') as x(s text);
  perform * from extensions.dblink('snap_a', format('select n.id::text from governance.nodes n join public.budget_holds h on n.id = any(h.path_node_ids) where h.id = %L order by n.id for update of n', h1)) as x(s text);

  -- the sweep has picked h1 and waits for the path.
  perform extensions.dblink_send_query('snap_b', 'select public.budget_expire_holds(''00000000-0000-0000-0000-000000000000'')::text');
  perform pg_sleep(0.3);
  if extensions.dblink_is_busy('snap_b') = 0 then
    raise exception 'FAIL: the sweep did not wait for a locked path'; end if;

  -- A commits h1 meanwhile and lets the path go.
  perform * from extensions.dblink('snap_a', format('select public.budget_commit(''00000000-0000-0000-0000-000000000000'',%L,0.5)::text', h1)) as x(s text);
  perform * from extensions.dblink('snap_a', 'commit') as x(s text);

  select x.r into r from extensions.dblink_get_result('snap_b') as x(r text);
  perform * from extensions.dblink_get_result('snap_b') as x(r text);

  perform extensions.dblink_disconnect('snap_a');
  perform extensions.dblink_disconnect('snap_b');

  if r <> '0'
     or (select status from public.budget_holds where id = h1) <> 'committed'
     or (select spent_amount from governance.nodes where id = org) <> 0.5
     or (select reserved_amount from governance.nodes where id = org) <> 2 then
    raise exception 'FAIL: a hold committed while the sweep waited was freed again (expired %, status %, spent %, reserved %)',
      r,
      (select status from public.budget_holds where id = h1),
      (select spent_amount from governance.nodes where id = org),
      (select reserved_amount from governance.nodes where id = org); end if;

  raise notice 'C3 hold expiry: a hold settled while the sweep waits is left alone ✓';
end $$;
:cleanup
\if :made_dblink
  drop extension dblink;
\endif
\echo 'BUDGET HOLD EXPIRY SNAPSHOT TEST PASSED'

\echo '== C3 hold renewal: a hold its call keeps renewing outlives its first expiry =='
begin;
  insert into core.org_units(tenant_id,id,parent_id,level,name,is_personal,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001b1',(select id from core.org_units where tenant_id='00000000-0000-0000-0000-000000000000' and parent_id is null),1,'RenewOrg',false,'t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001b2','b0d0e000-0000-0000-0000-0000000001b1',3,'RenewUser',true,'t');
  insert into governance.nodes(tenant_id,id,org_unit_id,cap_amount,enforcement,modified_by) values
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001b1','b0d0e000-0000-0000-0000-0000000001b1',1,'hard','t'),
    ('00000000-0000-0000-0000-000000000000','b0d0e000-0000-0000-0000-0000000001b2','b0d0e000-0000-0000-0000-0000000001b2',null,'hard','t');
  do $$
  declare
    t     constant uuid := '00000000-0000-0000-0000-000000000000';
    org   constant uuid := 'b0d0e000-0000-0000-0000-0000000001b1';
    usr   constant uuid := 'b0d0e000-0000-0000-0000-0000000001b2';
    h1    uuid;
    h2    uuid;
    ok    boolean;
  begin
    h1 := public.budget_reserve(t, usr, 0.9);
    -- its first expiry has passed, but the call is still running and renews it.
    update public.budget_holds set expires_at = now() - interval '1 second' where id = h1;
    ok := public.budget_extend_hold(t, h1, 30);
    if not ok or (select expires_at from public.budget_holds where id = h1) <> now() + interval '30 seconds' then
      raise exception 'FAIL: renewing a live hold did not move its expiry to now + ttl'; end if;

    -- neither the sweep nor a reserve on its path frees it, so the cap still holds.
    if public.budget_expire_holds(t) <> 0 or (select status from public.budget_holds where id = h1) <> 'active' then
      raise exception 'FAIL: the sweep freed a renewed hold'; end if;
    begin
      h2 := public.budget_reserve(t, usr, 0.9);
      raise exception 'FAIL: a reserve took the headroom of a renewed hold';
    exception when check_violation then null;
    end;
    if (select reserved_amount from governance.nodes where id = org) <> 0.9 then
      raise exception 'FAIL: a renewed hold lost its reserve'; end if;

    -- a hold that is no longer active is not renewed (nor brought back).
    perform public.budget_commit(t, h1, 0.4);
    if public.budget_extend_hold(t, h1, 30) or (select status from public.budget_holds where id = h1) <> 'committed' then
      raise exception 'FAIL: a settled hold was renewed'; end if;
    h2 := public.budget_reserve(t, usr, 0.5);
    update public.budget_holds set expires_at = now() - interval '1 second' where id = h2;
    perform public.budget_expire_holds(t);
    if public.budget_extend_hold(t, h2, 30) or (select status from public.budget_holds where id = h2) <> 'expired'
       or (select reserved_amount from governance.nodes where id = org) <> 0 then
      raise exception 'FAIL: an expired hold was renewed'; end if;

    -- a hold of another tenant is not renewed, and the ttl must be positive.
    if public.budget_extend_hold('11111111-1111-1111-1111-111111111111', h2, 30) then
      raise exception 'FAIL: a hold was renewed through another tenant'; end if;
    begin
      perform public.budget_extend_hold(t, h2, 0);
      raise exception 'FAIL: a hold was renewed with a ttl of 0';
    exception when invalid_parameter_value then null;
    end;

    raise notice 'C3 hold renewal ✓';
  end $$;
rollback;
\echo 'BUDGET HOLD RENEWAL TEST PASSED'

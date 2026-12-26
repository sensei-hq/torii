set search_path to governance, extensions;

-- C3 period rollover: how long one budget period lasts. A node's current period is
-- [period_started_at, period_started_at + budget_period_length(period)). Months are calendar months
-- (interval arithmetic), so a period started on the 31st ends on the last day of a shorter month.
create or replace function governance.budget_period_length(p_period governance.budget_period)
returns interval
language sql
immutable
as $$
  select case p_period
    when 'daily'   then interval '1 day'
    when 'weekly'  then interval '7 days'
    when 'monthly' then interval '1 month'
  end
$$;

comment on function governance.budget_period_length is
'C3: the length of one budget period (daily = 1 day, weekly = 7 days, monthly = 1 month).';

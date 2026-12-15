-- database/ddl/enum/runs/run_status.ddl
set search_path to runs;
-- TM-6 (torii#24): runs.scheduled_runs.status — the durable scheduler's lifecycle. 'pending' is a
-- detached submit queued for its first drive; 'waking' is a claimed (leased) row being driven;
-- 'paused' waits on next_wake or a force-wake; the other four are terminal ('rejected' is a run
-- the engine refused before driving it, e.g. at the version fence). Mirrors the gateway's orchestrator-core RunStatus — every value
-- of RunStatus::ALL needs a label here, or the store cannot write that status.
create type run_status as enum ('pending', 'waking', 'paused', 'completed', 'failed', 'cancelled', 'rejected');

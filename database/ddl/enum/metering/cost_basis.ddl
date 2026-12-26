-- database/ddl/enum/metering/cost_basis.ddl
set search_path to metering;

-- How far a ledger row's cost can be trusted — the engine's `CostBasis` (gateway v0.17.0),
-- in its snake_case wire form. Backs metering.inference_calls.cost_basis:
--   priced    — computed from operator pricing and the reported usage (or a flat fee)
--   unpriced  — the model has no pricing; the row's cost is a presumption, never a measured $0
--   unmetered — priced model, served, no usage reported; the cost is a presumption
--   presumed  — failed after dispatch with an unknowable billing outcome; the cost is a presumption
--   unbilled  — failed before anything could be billed; nothing charged
--
-- Bound-&str writes need $N::metering.cost_basis. Value additions flow through dbd reconcile.
create type cost_basis as enum ('priced', 'unpriced', 'unmetered', 'presumed', 'unbilled');

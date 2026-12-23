-- apps/admin/e2e/fixtures/billing-cap.teardown.sql
--
-- Removes exactly what billing-cap.seed.sql wrote, by unit id. Deleting the department cascades to
-- the team (org-tree self-FK) and to both caps (governance.nodes.org_unit_id). The team is deleted
-- by id as well, so it is removed even if an edit ever moved it out of the department.
-- Applied before the seed (so a crashed run re-seeds cleanly) and again after the spec.
\set ON_ERROR_STOP on

delete from core.org_units
 where id in ('e0000002-0000-4000-8000-000000000002', 'e0000001-0000-4000-8000-000000000001');

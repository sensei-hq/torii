import { test, expect } from '@playwright/test'
import { applyFixture, queryRow } from './db'
import { signIn } from './helpers'

// Integration — needs the live gateway (:8787) + Supabase (:55321/55322) with the seeded owner.
// The branch under edit is seeded (fixtures/billing-cap.seed.sql): a department under the org
// root and a team under it, each with non-default period, enforcement, alert and floor. Editing
// the team's cap on /billing goes through the real upsert RPC, and the row is then read back from
// the database — the cap moves, and the team keeps its parent and every other field.
// Self-cleaning: the teardown removes exactly the two seeded units.
const DEPT = 'e0000001-0000-4000-8000-000000000001'
const TEAM = 'e0000002-0000-4000-8000-000000000002'

/** The team's structure + cap facet, straight from the tables the upsert writes. */
const teamRow = () =>
	queryRow(
		`select ou.parent_id, ou.level, ou.name, n.cap_amount::float8 as cap, n.period::text,
		        n.enforcement::text, n.alert_threshold::float8 as alert, n.free_floor_enabled as floor
		   from core.org_units ou join governance.nodes n on n.org_unit_id = ou.id
		  where ou.id = '${TEAM}'`
	)

test.describe('billing cap edit', () => {
	test.beforeAll(() => applyFixture('billing-cap.seed.sql'))
	test.afterAll(() => applyFixture('billing-cap.teardown.sql'))

	test("editing a team's cap keeps its parent, period, enforcement, alert and floor", async ({
		page
	}) => {
		await signIn(page)
		await page
			.getByRole('link', { name: /budgets & billing/i })
			.first()
			.click()
		await expect(page.locator('main h1')).toHaveText(/budgets & billing/i, { timeout: 15_000 })

		const row = page.getByText('E2E Cap Team', { exact: true }).locator('xpath=..')
		await expect(row).toContainText('$100.00', { timeout: 10_000 })

		await row.getByRole('button', { name: 'Edit cap' }).click()
		await row.getByRole('textbox', { name: 'Budget cap amount' }).fill('150')
		await row.getByRole('button', { name: 'Save' }).click()
		// The page re-reads /v1/budgets after the save, so the new cap shown is the server's value.
		await expect(row).toContainText('$150.00', { timeout: 10_000 })

		expect(teamRow()).toEqual({
			parent_id: DEPT,
			level: '2',
			name: 'E2E Cap Team',
			cap: '150',
			period: 'weekly',
			enforcement: 'soft',
			alert: '0.8',
			floor: 'f'
		})
	})
})

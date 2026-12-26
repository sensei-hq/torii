import { test, expect, type APIRequestContext } from '@playwright/test'

import { queryRow, runSql } from './db'
import { adminEnv } from './helpers'

// A self-serve org starts on a finite budget, and without a provider of its own it is not
// served on the operator's keys (DECISIONS §12 (c)).
//
// The flow: sign up a fresh user, create an organization in onboarding, then check that
//   · the new org's root budget has a finite hard cap (never uncapped), and its platform
//     allowance — what it may spend on the operator's provider keys — exists;
//   · a chat call on the all-cloud `chat` chain is refused rather than served: 402 while the
//     org's own budget is $0, and after the owner raises it, 403 `provider_not_connected` (or
//     `platform_allowance_exhausted` where the operator allows operator keys), recorded in the
//     org's audit log.
//
// Gateway: the app and this spec both use PUBLIC_GATEWAY_URL — from the environment, else
// apps/admin/.env. Point both at a gateway built from the branch under test, e.g.
//
//   (services/gateway) PORT=8797 cargo run -p torii-gateway
//   (apps/admin)       PUBLIC_GATEWAY_URL=http://127.0.0.1:8797 \
//                        bunx playwright test e2e/onboarding-allowance.spec.ts
//
// Playwright starts the dev server with that environment unless one is already listening on
// its port (then that server's gateway is the one the onboarding screen calls). The database
// must carry governance.platform_allowances (`dbd apply`).
//
// The user and org are created per run at an RFC 2606 `.invalid` address (never claimed by
// domain auto-join) and removed afterwards.

const RUN = `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
const USER = { email: `e2e-allowance-${RUN}@e2e.invalid`, password: `e2e-allowance-${RUN}` }

const env = adminEnv()
const SUPABASE_URL = env.PUBLIC_SUPABASE_URL
const ANON_KEY = env.PUBLIC_SUPABASE_ANON_KEY
const GATEWAY_URL =
	process.env.PUBLIC_GATEWAY_URL ?? env.PUBLIC_GATEWAY_URL ?? 'http://127.0.0.1:8787'

/** Sign up through Supabase Auth; local config confirms new users immediately. */
async function signUp(request: APIRequestContext): Promise<void> {
	const res = await request.post(`${SUPABASE_URL}/auth/v1/signup`, {
		headers: { apikey: ANON_KEY, 'Content-Type': 'application/json' },
		data: USER
	})
	expect(res.ok(), `signup failed: ${res.status()} ${await res.text()}`).toBeTruthy()
}

/** A fresh access token for the user — after onboarding it carries the new tenant. */
async function accessToken(request: APIRequestContext): Promise<string> {
	const res = await request.post(`${SUPABASE_URL}/auth/v1/token?grant_type=password`, {
		headers: { apikey: ANON_KEY, 'Content-Type': 'application/json' },
		data: USER
	})
	expect(res.ok(), `token grant failed: ${res.status()} ${await res.text()}`).toBeTruthy()
	return (await res.json()).access_token
}

/** One chat call on the all-cloud `chat` chain, as the user. */
async function chat(request: APIRequestContext, token: string) {
	const res = await request.post(`${GATEWAY_URL}/v1/chat`, {
		headers: { Authorization: `Bearer ${token}` },
		data: { chain: 'chat', max_tokens: 16, messages: [{ role: 'user', content: 'hello' }] }
	})
	const text = await res.text()
	let code = ''
	try {
		code = JSON.parse(text).code ?? ''
	} catch {
		// a plain-text refusal carries no code
	}
	return { status: res.status(), code, text }
}

test.afterAll(() => {
	// Remove the user and the org they created. The org's audit rows are append-only, so only
	// they are deleted with triggers off; the tenant delete then cascades as usual.
	const sqlEmail = USER.email.replace(/'/g, "''")
	runSql(`
		begin;
		create temp table e2e_target on commit drop as
		  select u.id as profile_id, m.tenant_id
		    from auth.users u left join core.memberships m on m.profile_id = u.id
		   where u.email = '${sqlEmail}';
		set local session_replication_role = replica;
		delete from audit.audit_events where tenant_id in (select tenant_id from e2e_target);
		set local session_replication_role = origin;
		delete from core.profiles where id in (select profile_id from e2e_target);
		delete from core.tenants where id in (select tenant_id from e2e_target);
		delete from auth.users where id in (select profile_id from e2e_target);
		commit;
	`)
})

test('a new self-serve org starts on a finite budget and is not served without a provider', async ({
	page,
	request
}) => {
	expect(
		SUPABASE_URL && ANON_KEY,
		'apps/admin/.env must set the Supabase URL and anon key'
	).toBeTruthy()
	await signUp(request)

	// Onboarding through the UI: password sign-in lands a tenant-less user on /onboarding.
	await page.goto('/signin')
	await page.locator('input[type="email"]').fill(USER.email)
	const toggle = page.getByRole('button', { name: /sign in with a password/i })
	const pw = page.locator('input[type="password"]')
	await expect(async () => {
		if (!(await pw.isVisible())) await toggle.click()
		await expect(pw).toBeVisible({ timeout: 1000 })
	}).toPass({ timeout: 15_000 })
	await pw.fill(USER.password)
	await page.getByRole('button', { name: /^sign in$/i }).click()
	await expect(page).toHaveURL(/\/onboarding$/, { timeout: 15_000 })

	await page.getByLabel('Organization name').fill(`E2E Allowance ${RUN}`)
	await page.getByRole('button', { name: /create organization/i }).click()
	await expect(page).toHaveURL(/\/$/, { timeout: 15_000 })

	// The new org's root budget is finite and hard; its platform allowance exists.
	const org = queryRow(`
		select m.tenant_id, n.id as root, n.cap_amount, n.enforcement,
		       a.amount as allowance
		  from auth.users u
		  join core.memberships m on m.profile_id = u.id
		  join core.org_units ou on ou.tenant_id = m.tenant_id and ou.parent_id is null
		  join governance.nodes n on n.tenant_id = ou.tenant_id and n.org_unit_id = ou.id
		  left join governance.platform_allowances a on a.tenant_id = m.tenant_id
		 where u.email = '${USER.email}'`)
	expect(org.cap_amount, 'the root budget must not be uncapped').not.toBe('')
	expect(Number.isFinite(Number(org.cap_amount))).toBeTruthy()
	expect(org.enforcement).toBe('hard')
	expect(org.allowance, 'the org must have a platform allowance').not.toBe('')

	const token = await accessToken(request)

	// No provider of its own: the call is refused, never served.
	const first = await chat(request, token)
	expect([402, 403], first.text).toContain(first.status)
	expect(['budget_exceeded', 'provider_not_connected', 'platform_allowance_exhausted']).toContain(
		first.code
	)

	// The owner gives the org's own budget room; without a provider it is still refused, now
	// with the remedy, and the refusal is audited.
	const raised = await request.post(`${GATEWAY_URL}/rpc/budgets/upsert-node`, {
		headers: { Authorization: `Bearer ${token}` },
		data: {
			id: org.root,
			parent_id: null,
			kind: 'org',
			name: 'Organization',
			cap_amount: 5,
			enforcement: 'hard'
		}
	})
	expect(raised.ok(), await raised.text()).toBeTruthy()

	const second = await chat(request, token)
	expect(second.status, second.text).toBe(403)
	expect(['provider_not_connected', 'platform_allowance_exhausted']).toContain(second.code)

	const audited = queryRow(`
		select count(*) as n, max(data->>'code') as code from audit.audit_events
		 where tenant_id = '${org.tenant_id}' and action = 'inference.refused'`)
	expect(Number(audited.n)).toBeGreaterThan(0)
	expect(audited.code).toBe(second.code)
})

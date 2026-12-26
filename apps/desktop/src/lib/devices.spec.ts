import { describe, it, expect, vi } from 'vitest'
import { enrollThisDevice, type EnrollDeps } from './devices'

function fakeDeps(over: Partial<EnrollDeps> = {}): EnrollDeps {
	return {
		isE2E: false,
		meta: { name: 'Test Host', platform: 'macos', appVersion: '0.1.1' },
		getPubkey: vi.fn(async () => 'PUBKEY_B64'),
		signChallenge: vi.fn(async () => 'SIG_B64'),
		fetchNonce: vi.fn(async () => 'NONCE_HEX'),
		postEnroll: vi.fn(async () => ({ device_id: 'dev-1', existing: false })),
		...over
	}
}

describe('enrollThisDevice', () => {
	it('runs pubkey → nonce → sign → enroll in order with the server payload', async () => {
		const deps = fakeDeps()
		const order: string[] = []
		deps.getPubkey = vi.fn(async () => {
			order.push('pubkey')
			return 'PUBKEY_B64'
		})
		deps.fetchNonce = vi.fn(async () => {
			order.push('nonce')
			return 'NONCE_HEX'
		})
		deps.signChallenge = vi.fn(async (nonce: string) => {
			order.push(`sign:${nonce}`)
			return 'SIG_B64'
		})
		deps.postEnroll = vi.fn(async (payload) => {
			order.push('enroll')
			return { device_id: 'dev-1', existing: false, payload }
		})

		const result = await enrollThisDevice(deps)

		expect(result).toEqual({ enrolled: true, deviceId: 'dev-1', existing: false })
		expect(order).toEqual(['pubkey', 'nonce', 'sign:NONCE_HEX', 'enroll'])
		expect(deps.postEnroll).toHaveBeenCalledWith({
			pubkey: 'PUBKEY_B64',
			name: 'Test Host',
			platform: 'macos',
			app_version: '0.1.1',
			challenge_sig: 'SIG_B64'
		})
	})

	it('skips entirely in e2e mode (seeded session has no real token)', async () => {
		const deps = fakeDeps({ isE2E: true })
		const result = await enrollThisDevice(deps)
		expect(result).toEqual({ enrolled: false, skipped: true })
		expect(deps.getPubkey).not.toHaveBeenCalled()
		expect(deps.fetchNonce).not.toHaveBeenCalled()
	})

	it('surfaces gateway refusal instead of swallowing it', async () => {
		const deps = fakeDeps({
			postEnroll: vi.fn(async () => {
				throw new Error('/rpc/devices/enroll → 403')
			})
		})
		await expect(enrollThisDevice(deps)).rejects.toThrow('403')
	})
})

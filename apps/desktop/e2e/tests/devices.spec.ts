import { test, expect } from '../fixtures'

// Device enrollment keys (#70), driven in the real Tauri binary. The Ed25519
// keypair lives in the OS keychain behind Rust commands; the frontend only
// ever receives the public key and challenge signatures. Verifies the IPC
// surface: pubkey is stable across calls (get-or-create), signing is
// deterministic per nonce, and different nonces give different signatures.

async function invokeDevice(tauriPage: any, cmd: string, args: Record<string, unknown> = {}): Promise<any> {
	// The app exposes no global Tauri IPC object; devices.ts installs this IS_E2E-only hook.
	const call =
		cmd === 'device_pubkey'
			? 'window.__toriiDevices.pubkey()'
			: `window.__toriiDevices.sign(${JSON.stringify(args.nonce)})`
	return tauriPage.evaluate(`(${call})`)
}

test.describe('Devices — keychain enrollment key', () => {
	test('pubkey is stable and signatures are deterministic per nonce', async ({ tauriPage }) => {
		await expect(tauriPage.locator('[data-desktop-shell]')).toBeVisible({ timeout: 20_000 })

		const pubkey1 = await invokeDevice(tauriPage, 'device_pubkey')
		const pubkey2 = await invokeDevice(tauriPage, 'device_pubkey')
		expect(pubkey2).toEqual(pubkey1)
		// 32-byte Ed25519 public key, base64.
		expect(pubkey1).toMatch(/^[A-Za-z0-9+/]{43}=$/)

		const nonce = 'a'.repeat(64)
		const sig1 = await invokeDevice(tauriPage, 'device_sign_challenge', { nonce })
		const sig2 = await invokeDevice(tauriPage, 'device_sign_challenge', { nonce })
		expect(sig2).toEqual(sig1)
		// 64-byte Ed25519 signature, base64.
		expect(sig1).toMatch(/^[A-Za-z0-9+/]{86}==$/)

		const other = await invokeDevice(tauriPage, 'device_sign_challenge', {
			nonce: 'b'.repeat(64)
		})
		expect(other).not.toEqual(sig1)
	})
})

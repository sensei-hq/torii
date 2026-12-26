// Device enrollment (#70): prove possession of the keychain-held Ed25519 key
// and register this machine in the tenant fleet. The private key never leaves
// Rust — the frontend only ever sees the public key and challenge signatures.
import { invoke } from '@tauri-apps/api/core'
import { IS_E2E } from './e2e'
import pkg from '../../package.json'

export interface EnrollMeta {
	name: string
	platform: string
	appVersion: string
}

export interface EnrollPayload {
	pubkey: string
	name: string
	platform: string
	app_version: string
	challenge_sig: string
}

export interface EnrollDeps {
	isE2E: boolean
	meta: EnrollMeta
	getPubkey: () => Promise<string>
	signChallenge: (nonceHex: string) => Promise<string>
	fetchNonce: () => Promise<string>
	postEnroll: (payload: EnrollPayload) => Promise<{ device_id: string; existing: boolean }>
}

export type EnrollResult =
	| { enrolled: true; deviceId: string; existing: boolean }
	| { enrolled: false; skipped: true }

/** This machine's display identity for the fleet row. */
export function deviceMeta(): EnrollMeta {
	const platform =
		(navigator as Navigator & { userAgentData?: { platform?: string } }).userAgentData
			?.platform ??
		navigator.platform ??
		'unknown'
	return {
		name: `Torii Desktop (${platform})`,
		platform: platform.toLowerCase(),
		appVersion: pkg.version
	}
}

const defaultDeps: EnrollDeps = {
	isE2E: IS_E2E,
	get meta() {
		return deviceMeta()
	},
	getPubkey: () => invoke<string>('device_pubkey'),
	signChallenge: (nonceHex) => invoke<string>('device_sign_challenge', { nonce: nonceHex }),
	// Lazy: api.ts pulls $app/* aliases that unit tests (fake deps) never need.
	fetchNonce: async () => {
		const { gwPost } = await import('./api')
		const res = await gwPost<{ nonce: string }>('/rpc/devices/enroll-nonce', {})
		return res.nonce
	},
	postEnroll: async (payload) => {
		const { gwPost } = await import('./api')
		return gwPost('/rpc/devices/enroll', payload)
	}
}

/**
 * Enroll (or re-enroll, idempotently) this device. Best-effort by policy of
 * the caller: sign-in must not hard-fail on enrollment errors, but the caller
 * logs them — a silent no-op would hide a broken fleet row.
 */
// E2E seam (IS_E2E folds false in prod builds, so this is eliminated there): the Tauri
// e2e specs drive commands through this hook because the app does not expose the global
// Tauri IPC object. Only the public artifacts cross — pubkey + signatures, never the key.
if (IS_E2E) {
	;(globalThis as unknown as { __toriiDevices?: unknown }).__toriiDevices = {
		pubkey: () => invoke<string>('device_pubkey'),
		sign: (nonce: string) => invoke<string>('device_sign_challenge', { nonce })
	}
}

export async function enrollThisDevice(deps: EnrollDeps = defaultDeps): Promise<EnrollResult> {
	if (deps.isE2E) return { enrolled: false, skipped: true }
	const pubkey = await deps.getPubkey()
	const nonce = await deps.fetchNonce()
	const challengeSig = await deps.signChallenge(nonce)
	const res = await deps.postEnroll({
		pubkey,
		name: deps.meta.name,
		platform: deps.meta.platform,
		app_version: deps.meta.appVersion,
		challenge_sig: challengeSig
	})
	return { enrolled: true, deviceId: res.device_id, existing: res.existing }
}

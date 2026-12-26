//! Device enrollment keys (#70): an Ed25519 keypair held in the OS keychain.
//!
//! The private key never crosses the IPC boundary — the frontend asks Rust for
//! the public key and for a signature over the server-issued nonce; only those
//! two public artifacts leave this module. The gateway verifies the signature
//! server-side before upserting the `device.devices` row, so enrollment is a
//! proof of possession, not a claim.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ed25519_dalek::{Signer, SigningKey};

const KEYCHAIN_SERVICE: &str = "app.torii.desktop";
const KEYCHAIN_USER: &str = "device-signing-key";

/// Public key (base64) for a seed — the bytes the gateway stores at enroll.
fn pubkey_b64(seed: &[u8; 32]) -> String {
    B64.encode(SigningKey::from_bytes(seed).verifying_key().to_bytes())
}

/// Signature (base64) over `nonce`, matching the server's `verify_enrollment`:
/// the gateway verifies against the issued nonce hex string's own bytes.
fn sign_nonce_b64(seed: &[u8; 32], nonce: &[u8]) -> String {
    B64.encode(SigningKey::from_bytes(seed).sign(nonce).to_bytes())
}

/// Load the device signing seed from the OS keychain, generating and storing
/// one on first run. The seed itself never leaves Rust.
///
/// E2E builds (`e2e-testing`) back the seed with a process-local store instead:
/// the OS keychain prompts interactively on first access, which a headless
/// Tauri e2e run cannot answer. Same single auditable seam as the frontend's
/// `IS_E2E` — the real keychain path is the only store in production builds.
#[cfg(feature = "e2e-testing")]
fn load_or_create_seed() -> Result<[u8; 32], String> {
    use std::sync::{Mutex, OnceLock};
    static SEED: OnceLock<Mutex<[u8; 32]>> = OnceLock::new();
    let cell = SEED.get_or_init(|| {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).expect("OS randomness unavailable in e2e store");
        Mutex::new(seed)
    });
    Ok(*cell.lock().expect("e2e seed mutex poisoned"))
}

/// Load the device signing seed from the OS keychain, generating and storing
/// one on first run. The seed itself never leaves Rust.
#[cfg(not(feature = "e2e-testing"))]
fn load_or_create_seed() -> Result<[u8; 32], String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
        .map_err(|e| format!("keychain entry unavailable: {e}"))?;
    match entry.get_password() {
        Ok(stored) => {
            let bytes = B64
                .decode(stored.as_bytes())
                .map_err(|e| format!("stored device key is corrupt: {e}"))?;
            bytes
                .as_slice()
                .try_into()
                .map_err(|_| "stored device key has the wrong length".to_string())
        }
        Err(keyring::Error::NoEntry) => {
            // 32 bytes of OS randomness become the seed; the keypair derives deterministically.
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed).map_err(|e| format!("OS randomness unavailable: {e}"))?;
            entry
                .set_password(&B64.encode(seed))
                .map_err(|e| format!("could not store device key: {e}"))?;
            Ok(seed)
        }
        Err(e) => Err(format!("keychain read failed: {e}")),
    }
}

/// The device's enrollment public key (base64), creating the keypair in the
/// OS keychain on first use.
#[tauri::command]
pub fn device_pubkey() -> Result<String, String> {
    Ok(pubkey_b64(&load_or_create_seed()?))
}

/// Sign a server-issued enrollment nonce (the hex string's bytes) with the
/// keychain-held device key. Returns the base64 signature.
#[tauri::command]
pub fn device_sign_challenge(nonce: String) -> Result<String, String> {
    let seed = load_or_create_seed()?;
    Ok(sign_nonce_b64(&seed, nonce.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Verifier;

    #[test]
    fn pubkey_is_stable_for_a_seed() {
        let a = pubkey_b64(&[7u8; 32]);
        let b = pubkey_b64(&[7u8; 32]);
        assert_eq!(a, b);
        assert_ne!(a, pubkey_b64(&[8u8; 32]));
    }

    #[test]
    fn signature_verifies_against_the_pubkey() {
        let seed = [42u8; 32];
        let nonce = b"0123456789abcdef0123456789abcdef";
        let sig = B64.decode(sign_nonce_b64(&seed, nonce)).unwrap();
        let vk = SigningKey::from_bytes(&seed).verifying_key();
        let signature = ed25519_dalek::Signature::from_bytes(
            sig.as_slice().try_into().expect("64-byte signature"),
        );
        vk.verify(nonce, &signature).expect("signature must verify");
    }
}

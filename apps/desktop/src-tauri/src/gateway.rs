//! In-process inference engine for the Torii desktop app — the **local
//! plane** (Phase 1b).
//!
//! This builds an `Arc<gateway::Gateway>` that runs entirely inside the Tauri
//! process: no daemon, no HTTP hop. A single `embedded-llama` adapter
//! (in-process llama.cpp via `sensei-local-providers::EmbeddedLlamaAdapter`,
//! re-exported as `gateway::local::EmbeddedLlamaAdapter`) serves chat locally, with the model
//! bytes resolved through a two-stage registry — managed files first
//! (`~/.torii/models`), then a read-through view of the local Ollama cache
//! (`~/.ollama/models`). A model already pulled by Ollama (e.g. `gemma2:2b`) is
//! reused in place; nothing has to ship with the binary. The per-model worker
//! loads lazily on first inference.
//!
//! This mirrors Sensei's engine construction
//! (`crates/senseid/src/api/gateway_init.rs` + `gateway_embedded.rs`), trimmed
//! to the single local adapter the desktop needs today.
//!
//! The cloud / split-plane routing (external providers, table-driven config,
//! Keychain-resolved keys) is **Phase 2** and is intentionally absent here.

use std::path::PathBuf;
use std::sync::Arc;

// MIG-3 (v0.4.6): the local wing is `sensei-local-*`, re-exported under
// `gateway::local::*` when the `gateway` dep enables `local-llama-cpp`. The
// deleted `InferenceAdapter` trait → capability traits + `RegisterInto`
// (registry dispatches via `RegisterInto`; no `dyn InferenceAdapter` cast).
use gateway::adapters::noop::NoopAdapter;
use gateway::adapters::AdapterRegistry;
use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use gateway::types::capability::Capability;
use gateway::types::config::{
    ChainEntry, FallbackChainConfig, FallbackTrigger, GatewayConfig, ModelConfig, Plane,
    RouterConfig,
};
use gateway::{Gateway, GatewayError};

/// Build the in-process gateway: register the fallback + embedded-llama
/// adapters and wire the baseline local-chat config, returning a shared handle
/// ready for Tauri's managed state.
///
/// Async because adapter registration and llama.cpp backend init happen on the
/// async registry API. Never fails — if the llama.cpp backend can't initialise,
/// the `embedded-llama` adapter is simply skipped (logged) and the gateway
/// still returns with the noop fallback registered.
pub async fn build_gateway() -> Arc<Gateway> {
    let adapters = AdapterRegistry::new();

    // Always register noop as a graceful-degradation fallback so the registry
    // is never empty even if the native backend is unavailable.
    adapters.register(Arc::new(NoopAdapter)).await;

    register_embedded_llama(&adapters).await;

    let config = baseline_local_config();
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Arc::new(Gateway::new(config, adapters, cb))
}

/// Register the in-process llama.cpp adapter under the id `embedded-llama`,
/// backed by the process-wide shared llama backend and a Managed → Ollama
/// resolver chain (first hit wins).
async fn register_embedded_llama(adapters: &AdapterRegistry) {
    use gateway::local::{ChainedResolver, EmbeddedLlamaAdapter, ManagedResolver, OllamaResolver};

    let resolver = ChainedResolver::new()
        .push(Arc::new(ManagedResolver::new(managed_models_dir())))
        .push(Arc::new(OllamaResolver::new(ollama_models_dir())));

    match EmbeddedLlamaAdapter::with_shared_backend("embedded-llama", Arc::new(resolver)) {
        Ok(adapter) => {
            adapters.register(Arc::new(adapter)).await;
            log::info!("gateway: embedded-llama adapter registered (resolver: managed -> ollama)");
        }
        Err(e) => log::warn!("gateway: embedded-llama adapter unavailable: {e}"),
    }
}

/// The user's home directory. Falls back to the current dir if `HOME` is unset
/// (never expected on macOS/Linux desktop; keeps this infallible).
///
/// `pub(crate)` so the local-models commands (`commands::models`) resolve the
/// same `~/.torii` root this module already owns.
pub(crate) fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Torii's managed model directory, `~/.torii/models` (first leg of the resolver chain,
/// created if missing). Completes the rename off the old `~/.strategos/*` on-disk identity:
/// a one-time migration moves an existing `~/.strategos/models` to the new path so pulled
/// models are never orphaned (the concern that had deferred this). `local.db` already lives
/// under the Tauri app-data dir keyed by the bundle id `dev.torii.app`, so this dir was the
/// last `strategos`-named on-disk artifact.
///
/// `pub(crate)`: the local-models commands scan / pull into this same managed root.
pub(crate) fn managed_models_dir() -> PathBuf {
    let dir = home_dir().join(".torii").join("models");
    // One-time migration: relocate models pulled under the old brand rather than re-download.
    let legacy = home_dir().join(".strategos").join("models");
    if legacy.is_dir() && !dir.exists() {
        if let Some(parent) = dir.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::rename(&legacy, &dir) {
            Ok(()) => log::info!(
                "gateway: migrated {} -> {}",
                legacy.display(),
                dir.display()
            ),
            Err(e) => log::warn!("gateway: could not migrate {}: {e}", legacy.display()),
        }
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::warn!("gateway: could not create {}: {e}", dir.display());
    }
    dir
}

/// Local Ollama cache root (`~/.ollama/models`). Read-through only — the Ollama
/// daemon owns these bytes. Second leg of the resolver chain.
///
/// `pub(crate)`: the local-models commands enumerate this read-through cache too.
pub(crate) fn ollama_models_dir() -> PathBuf {
    home_dir().join(".ollama").join("models")
}

/// Baseline local config: one `embedded-llama` router, one `gemma2:2b` chat
/// model wired to it, and a `local-chat` fallback chain for `TextChat`. Other
/// installed models are added on first use by [`ensure_local_model`].
///
/// The `embedded-llama` [`RouterConfig`] entry is load-bearing, not decorative:
/// the engine's config validation requires every model's `provider` to have a
/// matching router (`GatewayBuilder::validate` Rule 4 —
/// `if !self.routers.contains_key(&model.provider)`), and the chain's
/// direct/tier-1 dispatch looks the adapter up by the [`ChainEntry::router`]
/// id. Both must equal the adapter id `"embedded-llama"`.
pub(crate) fn baseline_local_config() -> GatewayConfig {
    use std::collections::HashMap;

    let mut routers: HashMap<String, RouterConfig> = HashMap::new();
    routers.insert(
        "embedded-llama".into(),
        RouterConfig {
            // In-process pseudo-URL; there's no network endpoint. Non-empty so
            // config validation (which rejects empty router URLs) is satisfied.
            url: "embedded://embedded-llama".into(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: Some(120_000),
            headers: HashMap::new(),
            // gateway v0.17.0: the router id is the adapter id (`embedded-llama`).
            adapter: None,
            // gateway v0.18.0 (#237): the embedded engine runs on-device.
            plane: Plane::Local,
        },
    );

    let mut models: HashMap<String, ModelConfig> = HashMap::new();
    models.insert("gemma2:2b".into(), local_model_config("gemma2:2b"));

    let mut chains: HashMap<String, FallbackChainConfig> = HashMap::new();
    chains.insert(
        "local-chat".into(),
        FallbackChainConfig {
            id: "local-chat".into(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "gemma2:2b".into(),
                router: Some("embedded-llama".into()),
                api_model_id: None,
                priority: 1,
                // In-process: every attempt on this chain is recorded as on-device.
                plane: Plane::Local,
            }],
            fallback_triggers: vec![
                FallbackTrigger::RateLimit,
                FallbackTrigger::Timeout,
                FallbackTrigger::ProviderError,
            ],
        },
    );

    GatewayConfig {
        routers,
        models,
        chains,
        // MIG-3 (v0.4.6): AUTH constraints / fan-out panels / consensus workflows —
        // none used on the local plane. Empty defaults ⇒ no enforcement / undefined.
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

/// The engine's config entry for an installed local chat model `id`, served by the
/// `embedded-llama` adapter.
fn local_model_config(id: &str) -> ModelConfig {
    ModelConfig {
        id: id.into(),
        // The id the resolver keys on when locating the GGUF bytes in the
        // managed dir / Ollama cache.
        api_model_id: Some(id.into()),
        provider: "embedded-llama".into(),
        capabilities: vec![Capability::TextChat],
        context_window: 8_192,
        max_output_tokens: 1_024,
        pricing: None,
        family: None, // MIG-3 (v0.4.6): panel distinctness lineage; None ⇒ id-is-family
        // SP-CAT: no catalog metadata for an embedded local model — it has no
        // free-tier terms or cost band to declare. None ⇒ the engine derives what it can.
        catalog: None,
        // The embedded llama.cpp adapter rejects tools, images and schema-constrained
        // output; declaring that lets the engine skip this model up front rather than
        // dispatch a request it can only refuse.
        supports_structured_output: false,
        supports_tool_calling: false,
        supports_vision: false,
    }
}

/// Make sure the engine config has an entry for local model `id`, so a direct
/// `embedded-llama` + `id` call gets past selection (gateway v0.17.0 refuses a model
/// it has no config for with `ModelNotFound`; v0.16's `local-chat` walk sent any
/// model id to the adapter). The baseline registers only `gemma2:2b`; any other
/// installed model is added on first use. Entries are only ever added, under one
/// lock, so a concurrent turn never sees a model it needs disappear.
pub(crate) async fn ensure_local_model(gw: &Gateway, id: &str) -> Result<(), GatewayError> {
    static CONFIG_EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = CONFIG_EDIT.lock().await;

    let known: Vec<String> = gw
        .list_models()
        .await?
        .iter()
        .filter_map(|m| m["id"].as_str().map(str::to_owned))
        .collect();
    if known.iter().any(|k| k == id) {
        return Ok(());
    }
    let mut config = baseline_local_config();
    for model in known.iter().map(String::as_str).chain([id]) {
        config
            .models
            .entry(model.to_owned())
            .or_insert_with(|| local_model_config(model));
    }
    gw.try_update_config(config).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Construction smoke test: the gateway builds and the `embedded-llama`
    /// adapter lands in the registry. Does NOT run inference. Requires the
    /// llama.cpp backend to initialise (the toolchain is present on the dev
    /// machine); a failed backend init would skip registration and fail here.
    #[tokio::test]
    async fn builds_and_registers_embedded_adapter() {
        let gw = build_gateway().await;
        let adapters = gw.list_adapters().await;
        assert!(
            adapters.iter().any(|a| a == "embedded-llama"),
            "expected 'embedded-llama' in registered adapters: {adapters:?}"
        );
    }

    /// The on-device chain is recorded as `Plane::Local`, and the embedded model declares the
    /// request shapes llama.cpp cannot serve, so the engine skips it instead of dispatching.
    #[test]
    fn the_local_chain_runs_on_the_local_plane_and_declares_its_limits() {
        let cfg = baseline_local_config();
        let chain = &cfg.chains["local-chat"];
        assert!(chain.models.iter().all(|e| e.plane == Plane::Local));
        let model = &cfg.models["gemma2:2b"];
        assert!(!model.supports_structured_output);
        assert!(!model.supports_tool_calling);
        assert!(!model.supports_vision);
    }

    /// Registering a second local model keeps the first: entries are only ever added, so a
    /// turn on one model never loses its config to a concurrent turn on another.
    #[tokio::test]
    async fn ensuring_local_models_only_ever_adds_entries() {
        let gw = Gateway::new(
            baseline_local_config(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        ensure_local_model(&gw, "llama3.2:3b").await.unwrap();
        ensure_local_model(&gw, "qwen2.5-coder:1.5b").await.unwrap();
        ensure_local_model(&gw, "llama3.2:3b").await.unwrap();
        let mut ids: Vec<String> = gw
            .list_models()
            .await
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        assert_eq!(ids, ["gemma2:2b", "llama3.2:3b", "qwen2.5-coder:1.5b"]);
        assert!(gw.chains().await.contains_key("local-chat"));
    }
}

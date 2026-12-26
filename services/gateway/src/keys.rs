//! Provider credential policy for gateway routers.
//!
//! A key-requiring router can be served on one of two credentials:
//!
//! - the **tenant's own** (BYOK, F3), decrypted per request from the credential vault and
//!   passed to the engine as the per-call `credentials` override
//!   (`routes::chat::inject_tenant_credentials`);
//! - the **operator's** provider key, read from the env var the router's `api_key_env`
//!   names (populated by `torii_core::config::build_routers` from
//!   `catalog.routers.api_key_env_var`).
//!
//! Operator keys serve tenants only on routers the operator explicitly allows through
//! [`OPERATOR_KEY_ROUTERS_VAR`]. Unset, nothing is allowed — the production posture
//! (DECISIONS §12 (c)): a tenant without its own credential is never served on the operator's
//! key, and gets a "connect a provider" refusal instead. A development setup opts in
//! explicitly (`*` for every router).
//!
//! The policy is applied in two places, so neither alone has to hold the line:
//!
//! 1. **At boot** ([`apply_operator_allowance`]): a router the allowance does not cover loses
//!    its `api_key_env`, so neither [`env_key_resolver`] nor an adapter's own env lookup can
//!    present an operator key for it.
//! 2. **Per request** ([`TenantRouterPolicy::restrict`]): the engine is told to ignore every
//!    key-requiring router the tenant holds no credential for and the allowance does not
//!    cover. That also covers adapters with ambient credentials (e.g. an AWS credential
//!    chain), which no `api_key_env` controls.
//!
//! Routers that need no key (`api_key_env` unset, e.g. a local runtime) stay eligible for
//! every tenant.
//!
//! On a router the allowance covers, an operator key serves a tenant only within the tenant's
//! platform allowance (`crate::allowance`): [`TenantRouterPolicy::operator_routers`] names the
//! routers a request would reach on an operator key, and the caller reserves against the
//! allowance or excludes them ([`TenantRouterPolicy::exclude`]).

use std::collections::{BTreeSet, HashMap};
use std::fmt;

use gateway::types::config::GatewayConfig;
use gateway::types::credential::CredentialSource;
use gateway::types::error::{GatewayError, HumanAction};
use gateway::types::request::{InferenceRequest, InferenceResponse, RoutingPreferences};
use gateway::types::trace::{Attempt, AttemptStatus};
use gateway::Gateway;

/// Operator setting: the routers whose operator (env) provider key may serve a tenant that has
/// no credential of its own. A comma-separated list of router names, or `*` for every router.
/// Unset or empty: none.
pub const OPERATOR_KEY_ROUTERS_VAR: &str = "TORII_OPERATOR_KEY_ROUTERS";

/// Which routers' operator keys may serve tenants (see [`OPERATOR_KEY_ROUTERS_VAR`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OperatorKeyAllowance {
    /// No operator key serves a tenant. The default.
    #[default]
    None,
    /// Every router's operator key may serve a tenant (`*`).
    All,
    /// Only these routers' operator keys may serve a tenant.
    Routers(BTreeSet<String>),
}

impl OperatorKeyAllowance {
    /// Parse the setting's raw value: `*` is every router, otherwise a comma-separated list of
    /// router names (blank entries ignored). Absent or blank is [`OperatorKeyAllowance::None`].
    pub fn parse(raw: Option<&str>) -> Self {
        let raw = raw.unwrap_or_default().trim();
        if raw == "*" {
            return Self::All;
        }
        let routers: BTreeSet<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string)
            .collect();
        if routers.is_empty() {
            Self::None
        } else {
            Self::Routers(routers)
        }
    }

    /// Read the setting from the process environment.
    pub fn from_env() -> Self {
        Self::parse(std::env::var(OPERATOR_KEY_ROUTERS_VAR).ok().as_deref())
    }

    /// Whether `router`'s operator key may serve a tenant.
    pub fn allows(&self, router: &str) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Routers(routers) => routers.contains(router),
        }
    }
}

impl fmt::Display for OperatorKeyAllowance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::All => write!(f, "all routers"),
            Self::Routers(routers) => {
                write!(
                    f,
                    "{}",
                    routers.iter().cloned().collect::<Vec<_>>().join(", ")
                )
            }
        }
    }
}

/// The per-request half of the policy: which routers a tenant may be served on only with a
/// credential of its own. Built once at boot by [`apply_operator_allowance`]; the default
/// restricts nothing.
#[derive(Debug, Clone, Default)]
pub struct TenantRouterPolicy {
    /// Key-requiring routers the operator allowance does not cover.
    requires_tenant_credential: BTreeSet<String>,
    /// Key-requiring routers the operator allowance covers: a tenant without a credential of
    /// its own reaches them on the operator's key.
    operator_served: BTreeSet<String>,
    /// Every key-requiring router (allowed or not) — the boot summary's denominator.
    key_requiring: usize,
}

impl TenantRouterPolicy {
    /// Routers that serve a tenant only on the tenant's own credential.
    pub fn requires_tenant_credential(&self) -> &BTreeSet<String> {
        &self.requires_tenant_credential
    }

    /// Restrict `ireq` to the routers its tenant can be served on: those it carries a
    /// credential for (`ireq.credentials`, filled from the vault first), those that need no
    /// key, and those the operator allowance covers. Every other key-requiring router is added
    /// to the request's `routing.ignore` list, so the engine never selects it. A request with
    /// nothing to exclude is left untouched. Returns whether any router was excluded.
    pub fn restrict(&self, ireq: &mut InferenceRequest) -> bool {
        let excluded = without_credential(&self.requires_tenant_credential, ireq);
        Self::exclude(ireq, &excluded)
    }

    /// The routers `ireq` would reach on the operator's key: those the allowance covers that
    /// the request carries no tenant credential for. Empty when every call it can make is on
    /// the tenant's own credential or a keyless router.
    pub fn operator_routers(&self, ireq: &InferenceRequest) -> Vec<String> {
        without_credential(&self.operator_served, ireq)
    }

    /// Every router the operator allowance covers, whatever the request. A call with no
    /// tenant to charge (RAG embeddings) excludes them all.
    pub fn operator_served(&self) -> Vec<String> {
        self.operator_served.iter().cloned().collect()
    }

    /// Add `routers` to the request's `routing.ignore` list, so the engine never selects them.
    /// Returns whether there was anything to exclude.
    pub fn exclude(ireq: &mut InferenceRequest, routers: &[String]) -> bool {
        if routers.is_empty() {
            return false;
        }
        let ignore = ireq
            .routing
            .get_or_insert_with(RoutingPreferences::default)
            .ignore
            .get_or_insert_with(Default::default);
        for router in routers {
            if !ignore.routers.contains(router) {
                ignore.routers.push(router.clone());
            }
        }
        true
    }
}

/// The routers in `routers` that `ireq` carries no tenant credential for.
fn without_credential(routers: &BTreeSet<String>, ireq: &InferenceRequest) -> Vec<String> {
    routers
        .iter()
        .filter(|router| !ireq.credentials.contains_key(router.as_str()))
        .cloned()
        .collect()
}

/// Apply the operator-key allowance to the loaded config, before the engine is built from it.
///
/// A key-requiring router (one with an `api_key_env`) the allowance does not cover has its
/// `api_key_env` cleared, so no operator key can be resolved or read for it; the returned
/// [`TenantRouterPolicy`] lists those routers for the per-request restriction.
pub fn apply_operator_allowance(
    config: &mut GatewayConfig,
    allowance: &OperatorKeyAllowance,
) -> TenantRouterPolicy {
    let mut policy = TenantRouterPolicy::default();
    for (id, router) in config.routers.iter_mut() {
        if router.api_key_env.is_none() {
            continue;
        }
        policy.key_requiring += 1;
        if allowance.allows(id) {
            policy.operator_served.insert(id.clone());
        } else {
            router.api_key_env = None;
            policy.requires_tenant_credential.insert(id.clone());
        }
    }
    policy
}

/// Build a `router_id → env_var_name` map from the loaded [`GatewayConfig`].
///
/// Only routers that still have an `api_key_env` are included — after
/// [`apply_operator_allowance`], exactly the key-requiring routers the operator allows.
/// Routers with no env var (e.g. `ollama`, which uses no API key) are omitted, so the resolver
/// returns `None` for them.
pub fn router_env_map(config: &GatewayConfig) -> HashMap<String, String> {
    config
        .routers
        .iter()
        .filter_map(|(id, router)| {
            router
                .api_key_env
                .as_ref()
                .map(|env_var| (id.clone(), env_var.clone()))
        })
        .collect()
}

/// Build a resolver closure that maps `router_id → Option<api_key>` for
/// `Gateway::refresh_router_keys`.
///
/// The closure looks up the router id in `router_env` to find the env-var
/// name, then reads the live value via `std::env::var`. An empty string is
/// treated as absent (returns `None`) so placeholder entries in `.env` files
/// don't accidentally propagate as keys.
pub fn env_key_resolver(router_env: HashMap<String, String>) -> impl Fn(&str) -> Option<String> {
    move |router_id: &str| {
        let var = router_env.get(router_id)?;
        std::env::var(var).ok().filter(|v| !v.is_empty())
    }
}

/// The boot log line for the operator-key posture: the allowance, how many key-requiring
/// routers have an operator key available (`is_set` says whether an env var holds a value),
/// and how many serve tenants only on their own credential. Names routers and counts only —
/// never a key.
pub fn boot_summary(
    allowance: &OperatorKeyAllowance,
    router_env: &HashMap<String, String>,
    policy: &TenantRouterPolicy,
    is_set: impl Fn(&str) -> bool,
) -> String {
    let resolved = router_env.values().filter(|var| is_set(var)).count();
    format!(
        "keys: operator-key allowance: {allowance}; {resolved}/{} key-requiring routers have \
         an operator provider key; {} serve tenants only on their own credential",
        policy.key_requiring,
        policy.requires_tenant_credential().len(),
    )
}

/// Whether an engine failure means the tenant has no credential for any router that could have
/// served the request — the caller's to fix by connecting a provider, not a provider outage.
///
/// `excluded` is what [`TenantRouterPolicy::restrict`] returned for the request. True when the
/// engine itself asks for a credential, or when that policy excluded a router and the walk then
/// found nothing to serve the call without an attempt on the tenant's own credential — whatever
/// stopped the rest of the chain (nothing admitted, a keyless router unavailable on this
/// instance, a gated endpoint). A failed attempt on the tenant's own credential means a
/// provider is connected, so that failure is not read as a missing connection.
pub fn is_provider_not_connected(err: &GatewayError, excluded: bool) -> bool {
    match err {
        GatewayError::AllGated {
            human_action: Some(HumanAction::ProvideCredential),
            ..
        } => true,
        GatewayError::NoCandidates { .. }
        | GatewayError::AllAttemptsFailed { .. }
        | GatewayError::AllGated { .. } => {
            excluded
                && !attempts_of(err)
                    .iter()
                    .any(|a| a.credential_source == Some(CredentialSource::Caller))
        }
        _ => false,
    }
}

/// Run a tenant's call on the engine. Every tenant call path (`/v1/chat`, its stream and tool
/// turns, `/v1/ask`, the quality judge) executes through here, after
/// [`TenantRouterPolicy::restrict`].
///
/// The engine keeps one lockout per endpoint, whoever's credential the attempt presented. A
/// provider limit reported on a tenant's own credential (a 401, exhausted credits, a rate
/// limit on that key) belongs to that credential, so once the call returns, the lockout its
/// failed attempts left is cleared and the endpoint stays available to every other tenant.
/// The tenant's own call has already moved past it within the walk.
pub async fn execute_for_tenant(
    gateway: &Gateway,
    req: &InferenceRequest,
) -> Result<InferenceResponse, GatewayError> {
    let result = gateway.execute(req).await;
    let attempts = match &result {
        Ok(resp) => resp.attempts.as_slice(),
        Err(err) => attempts_of(err),
    };
    for attempt in attempts.iter().filter(|a| {
        a.status == AttemptStatus::Failed && a.credential_source == Some(CredentialSource::Caller)
    }) {
        // The engine's endpoint key: `router:model`.
        gateway.clear_lockout(&format!("{}:{}", attempt.adapter, attempt.model));
    }
    result
}

/// The attempts a failed call made, when the error carries them.
fn attempts_of(err: &GatewayError) -> &[Attempt] {
    match err {
        GatewayError::AllAttemptsFailed {
            attempts_detail, ..
        }
        | GatewayError::AllGated {
            attempts_detail, ..
        } => attempts_detail,
        _ => &[],
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gateway::adapters::capability::{ChatModel, EmbedModel, Model};
    use gateway::adapters::AdapterRegistry;
    use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
    use gateway::types::capability::Capability;
    use gateway::types::config::{
        ChainEntry, FallbackChainConfig, ModelConfig, Plane, RouterConfig,
    };
    use gateway::types::credential::CredentialSource;
    use gateway::types::error::GatewayError;
    use gateway::types::request::{InferenceRequest, Message, MessageRole, Payload};
    use gateway::Gateway;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    pub(crate) const CLOUD: &str = "cloud";
    const OTHER: &str = "other";
    pub(crate) const LOCAL: &str = "local";

    fn tenant_key() -> String {
        format!("sk-{}", "tenant-0f1e2d3c4b5a6978")
    }

    fn router(api_key_env: Option<&str>) -> RouterConfig {
        RouterConfig {
            adapter: None,
            plane: Plane::Cloud,
            url: "http://localhost".to_string(),
            api_key_env: api_key_env.map(str::to_string),
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    fn model(id: &str, router: &str) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            api_model_id: None,
            provider: router.to_string(),
            family: None,
            capabilities: vec![Capability::TextChat, Capability::TextEmbed],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    /// Two key-requiring routers (`cloud`, `other`) and one that needs no key (`local`),
    /// with a `chat` chain over the routers named in `chain`, in order, and `judge` and
    /// `embedding` chains over the same routers.
    fn config(chain: &[&str]) -> GatewayConfig {
        let mut config = GatewayConfig::default();
        config
            .routers
            .insert(CLOUD.into(), router(Some("TORII_TEST_CLOUD_KEY")));
        config
            .routers
            .insert(OTHER.into(), router(Some("TORII_TEST_OTHER_KEY")));
        config.routers.insert(LOCAL.into(), router(None));
        for r in [CLOUD, OTHER, LOCAL] {
            let id = format!("{r}-model");
            config.models.insert(id.clone(), model(&id, r));
        }
        for (id, capability) in [
            ("chat", Capability::TextChat),
            ("judge", Capability::TextChat),
            ("embedding", Capability::TextEmbed),
        ] {
            config.chains.insert(
                id.into(),
                FallbackChainConfig {
                    id: id.into(),
                    capability,
                    models: chain
                        .iter()
                        .enumerate()
                        .map(|(i, r)| ChainEntry {
                            model: format!("{r}-model"),
                            router: Some(r.to_string()),
                            api_model_id: None,
                            priority: i as u8 + 1,
                            plane: Default::default(),
                        })
                        .collect(),
                    fallback_triggers: vec![],
                },
            );
        }
        config
    }

    fn chat_request() -> InferenceRequest {
        InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: Some("chat".into()),
            payload: Payload::Chat {
                messages: vec![Message::text(MessageRole::User, "hello")],
                system: None,
                max_tokens: Some(16),
                temperature: None,
                tools: Vec::new(),
                response_format: None,
                tool_choice: None,
                top_p: None,
                stop: Vec::new(),
                seed: None,
                cacheable: false,
                thinking: None,
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
            credential_policy: Default::default(),
        }
    }

    /// A chat and embedding adapter that answers every call (after `delay`, when set) and
    /// records the key it was handed.
    struct Recording {
        id: String,
        calls: Arc<AtomicUsize>,
        keys: Arc<Mutex<Vec<Option<String>>>>,
        delay: Option<std::time::Duration>,
    }

    impl Recording {
        async fn record(&self, cfg: &RouterConfig) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.keys.lock().unwrap().push(cfg.api_key.clone());
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
        }
    }

    impl Model for Recording {
        fn id(&self) -> &str {
            &self.id
        }
        fn uses_router_credential(&self) -> bool {
            true
        }
    }

    #[async_trait::async_trait]
    impl ChatModel for Recording {
        async fn chat(
            &self,
            cfg: &RouterConfig,
            _req: &gateway::types::io::ChatRequest,
        ) -> Result<gateway::types::io::ChatResponse, GatewayError> {
            self.record(cfg).await;
            Ok(gateway::types::io::ChatResponse {
                content: Some("ok".into()),
                ..Default::default()
            })
        }
    }

    #[async_trait::async_trait]
    impl EmbedModel for Recording {
        async fn embed(
            &self,
            cfg: &RouterConfig,
            req: &gateway::types::io::EmbedRequest,
        ) -> Result<gateway::types::io::EmbedResponse, GatewayError> {
            self.record(cfg).await;
            Ok(gateway::types::io::EmbedResponse {
                embeddings: vec![vec![0.0; crate::rag::EMBED_DIM]; req.texts.len()],
                ..Default::default()
            })
        }
    }

    /// How [`engine_with_options`] builds its adapters and prices its models.
    #[derive(Debug, Clone, Copy, Default)]
    pub(crate) struct EngineOptions {
        /// A flat per-request price on every model; unpriced when `None`.
        pub per_request_usd: Option<f64>,
        /// How long every adapter takes to answer.
        pub delay: Option<std::time::Duration>,
    }

    pub(crate) type Seen = (Arc<AtomicUsize>, Arc<Mutex<Vec<Option<String>>>>);

    /// Build the engine the way `main` does: apply the allowance to the loaded config, then
    /// resolve operator keys through the (allowance-filtered) env map. The resolver stands in
    /// for the process environment, which holds an operator key for every router it is asked
    /// about.
    pub(crate) async fn engine(
        chain: &[&str],
        allowance: &OperatorKeyAllowance,
    ) -> (Gateway, TenantRouterPolicy, HashMap<&'static str, Seen>) {
        engine_with_options(chain, allowance, EngineOptions::default()).await
    }

    /// [`engine`], with its models priced and its adapters slowed as `options` says.
    pub(crate) async fn engine_with_options(
        chain: &[&str],
        allowance: &OperatorKeyAllowance,
        options: EngineOptions,
    ) -> (Gateway, TenantRouterPolicy, HashMap<&'static str, Seen>) {
        let mut config = config(chain);
        if let Some(fee) = options.per_request_usd {
            for model in config.models.values_mut() {
                model.pricing = Some(gateway::types::config::ModelPricing {
                    input_per_1k: 0.0,
                    output_per_1k: 0.0,
                    per_request: Some(fee),
                    cached_input_per_1k: None,
                    cache_write_per_1k: None,
                });
            }
        }
        let policy = apply_operator_allowance(&mut config, allowance);
        let env = router_env_map(&config);
        let registry = AdapterRegistry::new();
        let mut seen = HashMap::new();
        for r in [CLOUD, OTHER, LOCAL] {
            let calls = Arc::new(AtomicUsize::new(0));
            let keys = Arc::new(Mutex::new(Vec::new()));
            let adapter = Arc::new(Recording {
                id: r.to_string(),
                calls: calls.clone(),
                keys: keys.clone(),
                delay: options.delay,
            });
            registry.register_chat(adapter.clone()).await;
            registry.register_embed(adapter).await;
            seen.insert(r, (calls, keys));
        }
        let gw = Gateway::new(
            config,
            registry,
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        gw.refresh_router_keys(move |router| {
            env.get(router).map(|var| format!("sk-operator-{var}"))
        })
        .await;
        (gw, policy, seen)
    }

    pub(crate) fn calls(seen: &HashMap<&'static str, Seen>, router: &str) -> usize {
        seen[router].0.load(Ordering::SeqCst)
    }

    #[test]
    fn the_operator_key_allowance_is_off_unless_the_operator_names_routers() {
        assert_eq!(
            OperatorKeyAllowance::parse(None),
            OperatorKeyAllowance::None
        );
        assert_eq!(
            OperatorKeyAllowance::parse(Some("  ")),
            OperatorKeyAllowance::None
        );
        assert_eq!(
            OperatorKeyAllowance::parse(Some("*")),
            OperatorKeyAllowance::All
        );
        assert_eq!(
            OperatorKeyAllowance::parse(Some(" cloud, ,local ")),
            OperatorKeyAllowance::Routers(BTreeSet::from(["cloud".into(), "local".into()]))
        );
        assert!(!OperatorKeyAllowance::None.allows(CLOUD));
        assert!(OperatorKeyAllowance::All.allows(CLOUD));
        assert!(OperatorKeyAllowance::parse(Some("cloud")).allows(CLOUD));
        assert!(!OperatorKeyAllowance::parse(Some("cloud")).allows(OTHER));
    }

    // With no allowance (the default, and what production runs with) no router keeps a way to
    // reach an operator env key: the resolver map is empty, and `api_key_env` is cleared so an
    // adapter's own env lookup finds nothing either. The boot summary reports 0 operator keys.
    #[test]
    fn without_an_allowance_no_router_can_present_an_operator_env_key() {
        let mut config = config(&[CLOUD]);
        let policy = apply_operator_allowance(&mut config, &OperatorKeyAllowance::None);
        assert!(router_env_map(&config).is_empty());
        assert!(config.routers.values().all(|r| r.api_key_env.is_none()));
        assert_eq!(
            policy.requires_tenant_credential(),
            &BTreeSet::from([CLOUD.to_string(), OTHER.to_string()])
        );
        let summary = boot_summary(
            &OperatorKeyAllowance::None,
            &router_env_map(&config),
            &policy,
            |_| true,
        );
        assert!(summary.contains("0/2"), "{summary}");
    }

    #[test]
    fn an_allowance_keeps_the_operator_key_only_for_the_routers_it_names() {
        let mut config = config(&[CLOUD]);
        let allowance = OperatorKeyAllowance::parse(Some("cloud"));
        let policy = apply_operator_allowance(&mut config, &allowance);
        let env = router_env_map(&config);
        assert_eq!(
            env,
            HashMap::from([(CLOUD.to_string(), "TORII_TEST_CLOUD_KEY".to_string())])
        );
        assert_eq!(
            policy.requires_tenant_credential(),
            &BTreeSet::from([OTHER.to_string()])
        );
        let summary = boot_summary(&allowance, &env, &policy, |_| true);
        assert!(summary.contains("1/2"), "{summary}");
    }

    #[test]
    fn a_request_is_restricted_to_routers_the_tenant_can_be_served_on() {
        let mut config = config(&[CLOUD]);
        let policy = apply_operator_allowance(&mut config, &OperatorKeyAllowance::None);

        let mut none = chat_request();
        policy.restrict(&mut none);
        let ignored = none.routing.expect("restricted").ignore.expect("ignore");
        assert_eq!(ignored.routers, vec![CLOUD.to_string(), OTHER.to_string()]);

        let mut connected = chat_request();
        connected.credentials.insert(OTHER.into(), tenant_key());
        policy.restrict(&mut connected);
        let ignored = connected
            .routing
            .expect("restricted")
            .ignore
            .expect("ignore");
        assert_eq!(ignored.routers, vec![CLOUD.to_string()]);

        // Every key-requiring router connected: nothing to exclude, the request is untouched.
        let mut all = chat_request();
        all.credentials.insert(CLOUD.into(), tenant_key());
        all.credentials.insert(OTHER.into(), tenant_key());
        policy.restrict(&mut all);
        assert!(all.routing.is_none());
    }

    #[tokio::test]
    async fn a_tenant_without_a_credential_never_reaches_a_key_requiring_router() {
        let (gw, policy, seen) = engine(&[CLOUD, OTHER], &OperatorKeyAllowance::None).await;
        let mut req = chat_request();
        let excluded = policy.restrict(&mut req);

        let err = gw.execute(&req).await.expect_err("nothing is servable");

        assert!(is_provider_not_connected(&err, excluded), "{err}");
        assert_eq!(calls(&seen, CLOUD), 0);
        assert_eq!(calls(&seen, OTHER), 0);
    }

    #[tokio::test]
    async fn a_tenant_without_a_credential_is_still_served_by_a_router_that_needs_no_key() {
        let (gw, policy, seen) = engine(&[CLOUD, LOCAL], &OperatorKeyAllowance::None).await;
        let mut req = chat_request();
        policy.restrict(&mut req);

        let resp = gw.execute(&req).await.expect("the keyless router serves");

        assert_eq!(calls(&seen, CLOUD), 0);
        assert_eq!(calls(&seen, LOCAL), 1);
        assert_eq!(resp.attempts.len(), 1);
    }

    #[tokio::test]
    async fn a_connected_tenant_is_served_on_its_own_key() {
        let (gw, policy, seen) = engine(&[CLOUD], &OperatorKeyAllowance::None).await;
        let mut req = chat_request();
        req.credentials.insert(CLOUD.into(), tenant_key());
        policy.restrict(&mut req);

        let resp = gw.execute(&req).await.expect("served on the tenant key");

        assert_eq!(*seen[CLOUD].1.lock().unwrap(), vec![Some(tenant_key())]);
        assert_eq!(
            resp.attempts[0].credential_source,
            Some(CredentialSource::Caller)
        );
    }

    #[tokio::test]
    async fn an_allowed_router_serves_a_tenant_on_the_operator_key() {
        let allowance = OperatorKeyAllowance::parse(Some("cloud"));
        let (gw, policy, seen) = engine(&[OTHER, CLOUD], &allowance).await;
        let mut req = chat_request();
        policy.restrict(&mut req);

        let resp = gw.execute(&req).await.expect("the allowed router serves");

        assert_eq!(calls(&seen, OTHER), 0);
        assert_eq!(
            *seen[CLOUD].1.lock().unwrap(),
            vec![Some("sk-operator-TORII_TEST_CLOUD_KEY".to_string())]
        );
        assert_eq!(
            resp.attempts[0].credential_source,
            Some(CredentialSource::Operator)
        );
    }

    /// A chat adapter that answers only when handed [`tenant_key`], and otherwise reports the
    /// provider's 401 — a tenant credential the provider does not accept.
    struct AcceptsOnlyTenantKey {
        id: String,
    }

    impl Model for AcceptsOnlyTenantKey {
        fn id(&self) -> &str {
            &self.id
        }
        fn uses_router_credential(&self) -> bool {
            true
        }
    }

    #[async_trait::async_trait]
    impl ChatModel for AcceptsOnlyTenantKey {
        async fn chat(
            &self,
            cfg: &RouterConfig,
            _req: &gateway::types::io::ChatRequest,
        ) -> Result<gateway::types::io::ChatResponse, GatewayError> {
            if cfg.api_key.as_deref() != Some(tenant_key().as_str()) {
                return Err(GatewayError::Authentication {
                    adapter: self.id.clone(),
                    message: "invalid x-api-key".into(),
                });
            }
            Ok(gateway::types::io::ChatResponse {
                content: Some("ok".into()),
                ..Default::default()
            })
        }
    }

    /// An engine over `chain` with no operator-key allowance, whose only adapters are `chat`.
    async fn engine_with(
        chain: &[&str],
        chat: Vec<Arc<dyn ChatModel>>,
    ) -> (Gateway, TenantRouterPolicy) {
        let mut config = config(chain);
        let policy = apply_operator_allowance(&mut config, &OperatorKeyAllowance::None);
        let registry = AdapterRegistry::new();
        for adapter in chat {
            registry.register_chat(adapter).await;
        }
        let gw = Gateway::new(
            config,
            registry,
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        (gw, policy)
    }

    // A provider refusing one tenant's credential says nothing about anyone else's: the next
    // tenant's call on the same router, with a credential the provider accepts, is served.
    #[tokio::test]
    async fn a_refused_tenant_credential_leaves_the_router_serving_other_tenants() {
        let (gw, policy) = engine_with(
            &[CLOUD],
            vec![Arc::new(AcceptsOnlyTenantKey { id: CLOUD.into() })],
        )
        .await;

        let mut refused = chat_request();
        refused
            .credentials
            .insert(CLOUD.into(), "sk-not-accepted".into());
        policy.restrict(&mut refused);
        execute_for_tenant(&gw, &refused)
            .await
            .expect_err("the provider refuses the credential");

        let mut accepted = chat_request();
        accepted.credentials.insert(CLOUD.into(), tenant_key());
        policy.restrict(&mut accepted);
        let resp = execute_for_tenant(&gw, &accepted)
            .await
            .expect("another tenant's accepted credential is served");
        assert_eq!(
            resp.attempts[0].credential_source,
            Some(CredentialSource::Caller)
        );
    }

    // The policy excluded the key-requiring router, and the rest of the chain could not serve
    // (here a keyless router with no adapter on this instance): the tenant's remedy is still
    // to connect a provider, not to wait out an outage.
    #[tokio::test]
    async fn a_policy_exclusion_reads_as_provider_not_connected_whatever_else_failed() {
        let (gw, policy) = engine_with(&[CLOUD, LOCAL], vec![]).await;
        let mut req = chat_request();
        let excluded = policy.restrict(&mut req);

        let err = execute_for_tenant(&gw, &req)
            .await
            .expect_err("nothing on the chain can serve");

        assert!(excluded);
        assert!(is_provider_not_connected(&err, excluded), "{err}");
    }

    // A tenant whose own credential was tried has connected a provider; that attempt failing is
    // not a missing connection, even when the policy excluded another router.
    #[tokio::test]
    async fn a_failed_attempt_on_the_tenants_own_credential_is_not_provider_not_connected() {
        let (gw, policy) = engine_with(
            &[CLOUD, OTHER],
            vec![Arc::new(AcceptsOnlyTenantKey { id: CLOUD.into() })],
        )
        .await;
        let mut req = chat_request();
        req.credentials
            .insert(CLOUD.into(), "sk-not-accepted".into());
        let excluded = policy.restrict(&mut req);

        let err = execute_for_tenant(&gw, &req)
            .await
            .expect_err("the provider refuses the credential");

        assert!(excluded);
        assert!(!is_provider_not_connected(&err, excluded), "{err}");
    }

    #[test]
    fn only_a_credential_shortfall_reads_as_provider_not_connected() {
        assert!(!is_provider_not_connected(
            &GatewayError::NoCandidates {
                capability: Capability::TextChat,
                skipped: vec!["cloud:cloud-model — router disabled".into()],
            },
            false
        ));
        assert!(!is_provider_not_connected(
            &GatewayError::Timeout {
                adapter: CLOUD.into(),
                model: "cloud-model".into(),
                duration_ms: 1,
            },
            true
        ));
    }

    /// Captures everything the gateway logs while it runs, so a test can scan it.
    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
        type Writer = LogBuffer;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    // Neither the tenant's key nor an operator key appears in anything logged while the boot
    // summary is written and a tenant-keyed call runs, nor in the stored routing trace — which
    // records whose credential served the call.
    #[tokio::test(flavor = "current_thread")]
    async fn no_key_material_reaches_the_logs_or_the_trace() {
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(logs.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let allowance = OperatorKeyAllowance::parse(Some("other"));
        let (gw, policy, _seen) = engine(&[CLOUD, OTHER], &allowance).await;
        tracing::info!(
            "{}",
            boot_summary(&allowance, &HashMap::new(), &policy, |_| true)
        );
        let mut req = chat_request();
        req.credentials.insert(CLOUD.into(), tenant_key());
        policy.restrict(&mut req);
        let resp = gw.execute(&req).await.expect("served");
        let trace = crate::routes::chat::build_trace(
            uuid::Uuid::new_v4(),
            Capability::TextChat,
            &resp,
            1,
            chrono::Utc::now(),
        );
        let trace_json = serde_json::to_string(&trace.trace).unwrap();

        let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(!logged.is_empty(), "the capture saw the gateway's logs");
        for secret in [tenant_key(), "sk-operator-".to_string()] {
            assert!(!logged.contains(&secret), "logs carry key material");
            assert!(!trace_json.contains(&secret), "trace carries key material");
        }
        assert!(
            trace_json.contains(r#""credential_source":"caller""#),
            "{trace_json}"
        );
    }
}

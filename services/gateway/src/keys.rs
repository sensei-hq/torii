//! Provider key resolution for gateway routers.
//!
//! Resolves each router's `api_key_env` (the env-var name stored in
//! `RouterConfig`) to a live key value via `std::env::var` at call time.
//!
//! The `GatewayConfig` already carries the env-var name per router
//! (populated by `torii_core::config::build_routers` from `catalog.routers.api_key_env_var`).
//! This module bridges that name to the actual secret present in the process
//! environment so `Gateway::refresh_router_keys` can inject it.
//!
//! # TODO(F3): replace env resolution with the router_credentials AES-GCM vault decryption

use std::collections::HashMap;

use gateway::types::config::GatewayConfig;

/// Build a `router_id → env_var_name` map from the loaded [`GatewayConfig`].
///
/// Only routers that have a non-`None` `api_key_env` field are included.
/// Routers with no configured env var (e.g. `ollama`, which uses no API key)
/// are omitted — the resolver will return `None` for them automatically.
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

/// Build a resolver closure that maps `router_id → Option<api_key>`.
///
/// The closure looks up the router id in `router_env` to find the env-var
/// name, then reads the live value via `std::env::var`. An empty string is
/// treated as absent (returns `None`) so placeholder entries in `.env` files
/// don't accidentally propagate as keys.
///
/// # TODO(F3): replace env resolution with the router_credentials AES-GCM vault decryption
pub fn env_key_resolver(router_env: HashMap<String, String>) -> impl Fn(&str) -> Option<String> {
    move |router_id: &str| {
        let var = router_env.get(router_id)?;
        std::env::var(var).ok().filter(|v| !v.is_empty())
    }
}

// Inert placeholders so the policy tests below compile; the next commit implements them.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorKeyAllowance {
    None,
    All,
    Routers(std::collections::BTreeSet<String>),
}

#[cfg_attr(not(test), allow(dead_code))]
impl OperatorKeyAllowance {
    pub fn parse(_raw: Option<&str>) -> Self {
        Self::All
    }
    pub fn allows(&self, _router: &str) -> bool {
        true
    }
}

#[derive(Debug, Clone, Default)]
pub struct TenantRouterPolicy {
    requires_tenant_credential: std::collections::BTreeSet<String>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl TenantRouterPolicy {
    pub fn requires_tenant_credential(&self) -> &std::collections::BTreeSet<String> {
        &self.requires_tenant_credential
    }
    pub fn restrict(&self, _ireq: &mut gateway::types::request::InferenceRequest) {}
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_operator_allowance(
    _config: &mut GatewayConfig,
    _allowance: &OperatorKeyAllowance,
) -> TenantRouterPolicy {
    TenantRouterPolicy::default()
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn boot_summary(
    _allowance: &OperatorKeyAllowance,
    _router_env: &HashMap<String, String>,
    _policy: &TenantRouterPolicy,
    _is_set: impl Fn(&str) -> bool,
) -> String {
    String::new()
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn is_provider_not_connected(_err: &gateway::types::error::GatewayError) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway::adapters::capability::{ChatModel, Model};
    use gateway::adapters::AdapterRegistry;
    use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
    use gateway::types::capability::Capability;
    use gateway::types::config::{ChainEntry, FallbackChainConfig, ModelConfig, RouterConfig};
    use gateway::types::credential::CredentialSource;
    use gateway::types::error::GatewayError;
    use gateway::types::request::{InferenceRequest, Message, MessageRole, Payload};
    use gateway::Gateway;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const CLOUD: &str = "cloud";
    const OTHER: &str = "other";
    const LOCAL: &str = "local";

    fn tenant_key() -> String {
        format!("sk-{}", "tenant-0f1e2d3c4b5a6978")
    }

    fn router(api_key_env: Option<&str>) -> RouterConfig {
        RouterConfig {
            adapter: None,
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
            capabilities: vec![Capability::TextChat],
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
    /// with a `chat` chain over the routers named in `chain`, in order.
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
        config.chains.insert(
            "chat".into(),
            FallbackChainConfig {
                id: "chat".into(),
                capability: Capability::TextChat,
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

    /// A chat adapter that answers every call and records the key it was handed.
    struct Recording {
        id: String,
        calls: Arc<AtomicUsize>,
        keys: Arc<Mutex<Vec<Option<String>>>>,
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
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.keys.lock().unwrap().push(cfg.api_key.clone());
            Ok(gateway::types::io::ChatResponse {
                content: Some("ok".into()),
                ..Default::default()
            })
        }
    }

    type Seen = (Arc<AtomicUsize>, Arc<Mutex<Vec<Option<String>>>>);

    /// Build the engine the way `main` does: apply the allowance to the loaded config, then
    /// resolve operator keys through the (allowance-filtered) env map. The resolver stands in
    /// for the process environment, which holds an operator key for every router it is asked
    /// about.
    async fn engine(
        chain: &[&str],
        allowance: &OperatorKeyAllowance,
    ) -> (Gateway, TenantRouterPolicy, HashMap<&'static str, Seen>) {
        let mut config = config(chain);
        let policy = apply_operator_allowance(&mut config, allowance);
        let env = router_env_map(&config);
        let registry = AdapterRegistry::new();
        let mut seen = HashMap::new();
        for r in [CLOUD, OTHER, LOCAL] {
            let calls = Arc::new(AtomicUsize::new(0));
            let keys = Arc::new(Mutex::new(Vec::new()));
            registry
                .register_chat(Arc::new(Recording {
                    id: r.to_string(),
                    calls: calls.clone(),
                    keys: keys.clone(),
                }))
                .await;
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

    fn calls(seen: &HashMap<&'static str, Seen>, router: &str) -> usize {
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
        policy.restrict(&mut req);

        let err = gw.execute(&req).await.expect_err("nothing is servable");

        assert!(is_provider_not_connected(&err), "{err}");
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

    #[test]
    fn only_a_credential_shortfall_reads_as_provider_not_connected() {
        assert!(!is_provider_not_connected(&GatewayError::NoCandidates {
            capability: Capability::TextChat,
            skipped: vec!["cloud:cloud-model — router disabled".into()],
        }));
        assert!(!is_provider_not_connected(&GatewayError::Timeout {
            adapter: CLOUD.into(),
            model: "cloud-model".into(),
            duration_ms: 1,
        }));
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

//! C5 · embedding — the single mock↔prod seam.
//!
//! [`EngineEmbedder`] is the prod path: config-driven embedding via the sensei engine's `TextEmbed`
//! capability over a named chain (model id + chain are operator config — no-hardcoded-ops).
//! `StubEmbedder` (test-only) is the deterministic, hermetic test path (no model, no network). [`validate_dim`]
//! is THE enforcement layer: the crate reads the model's output shape at runtime and performs no
//! dimension check, so a mis-configured (non-1024-dim) model is caught here — fail-closed — rather
//! than corrupting the `vector(1024)` index.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use gateway::types::{
    capability::Capability,
    config::{FallbackChainConfig, GatewayConfig},
    request::{InferenceRequest, Payload},
};
#[cfg(test)]
use sha2::{Digest, Sha256};

use uuid::Uuid;

use super::{RagError, EMBED_DIM};
use crate::state::TenantKeyCache;

/// Produces embeddings for a batch of texts. Output dimensionality is the fixed [`EMBED_DIM`]
/// contract, enforced by [`validate_dims`] — not a per-embedder property.
#[async_trait]
pub trait Embedder: Send + Sync {
    async fn embed(
        &self,
        caller: &EmbedCaller,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, RagError>;
}

/// Who an embedding is for: the tenant whose BYOK credentials serve it, and the caller (a
/// `core.profiles` id, == the token subject) whose budget node pays for it.
#[derive(Debug, Clone, Copy)]
pub struct EmbedCaller {
    pub tenant: Uuid,
    pub subject: Uuid,
}

/// The embedding chain the gateway serves RAG with, once checked against the catalog at boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedChain {
    /// The chain name (`TORII_EMBED_CHAIN`).
    pub name: String,
    /// The one model every step of the chain runs — recorded on each ingested document.
    pub model: String,
}

/// Check a configured embedding chain against the `vector(1024)` contract. Ready only when the
/// chain exists, is an embedding chain, runs ONE model (two models embed into two vector spaces:
/// a fallback from one to the other would index or query with incomparable vectors and silently
/// wreck retrieval — the same model on several routers is fine), and that model's
/// catalog-declared output dimension equals [`EMBED_DIM`]. `declared_dims` maps a model to the
/// `output_dim` its `embedding` capability row declares. The `Err` is the operator-facing reason.
pub fn check_embed_chain(
    name: &str,
    chain: Option<&FallbackChainConfig>,
    declared_dims: &HashMap<String, i64>,
) -> Result<EmbedChain, String> {
    let chain = chain.ok_or_else(|| {
        format!(
            "embedding chain '{name}' is not configured \
             (no active chain with active members in the catalog)"
        )
    })?;
    if chain.capability != Capability::TextEmbed {
        return Err(format!(
            "chain '{name}' is a {:?} chain, not an embedding chain",
            chain.capability
        ));
    }
    let model = chain
        .models
        .first()
        .map(|e| e.model.clone())
        .ok_or_else(|| format!("embedding chain '{name}' has no members"))?;
    if let Some(other) = chain.models.iter().find(|e| e.model != model) {
        return Err(format!(
            "embedding chain '{name}' must run one model (one vector space); \
             it mixes '{model}' and '{}'",
            other.model
        ));
    }
    match declared_dims.get(&model) {
        Some(&d) if d == EMBED_DIM as i64 => Ok(EmbedChain {
            name: name.to_string(),
            model,
        }),
        Some(&d) => Err(format!(
            "embedding model '{model}' (chain '{name}') declares output_dim {d}, \
             but the index is vector({EMBED_DIM})"
        )),
        None => Err(format!(
            "embedding model '{model}' (chain '{name}') declares no output_dim on its catalog \
             embedding capability; the index is vector({EMBED_DIM})"
        )),
    }
}

/// Resolve and check the named embedding chain against the loaded config and the catalog's
/// declared output dimensions (`catalog.model_capabilities.capability_details->>'output_dim'`
/// on the `embedding` capability).
pub async fn resolve_embed_chain(
    pool: &sqlx::PgPool,
    config: &GatewayConfig,
    name: &str,
) -> Result<EmbedChain, String> {
    let chain = config.chains.get(name);
    let models: Vec<String> = chain
        .map(|c| c.models.iter().map(|e| e.model.clone()).collect())
        .unwrap_or_default();
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "select m.full_name::text, (mc.capability_details->>'output_dim')::bigint \
           from catalog.models m \
           join catalog.model_capabilities mc on mc.model_id = m.id and mc.supported \
           join catalog.capability_types c on c.id = mc.capability_id and c.name = 'embedding' \
          where m.full_name = any($1) and mc.capability_details ? 'output_dim'",
    )
    .bind(&models)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("embedding chain '{name}': catalog lookup failed: {e}"))?;
    check_embed_chain(name, chain, &rows.into_iter().collect())
}

/// Validate a single embedding row's dimensionality (fail-closed).
pub fn validate_dim(v: &[f32]) -> Result<(), RagError> {
    if v.len() != EMBED_DIM {
        return Err(RagError::Dim {
            expected: EMBED_DIM,
            got: v.len(),
        });
    }
    Ok(())
}

/// Validate every row of a batch (used before the `vector(1024)` bind in `DocStore::insert_chunks`).
pub fn validate_dims(rows: &[Vec<f32>]) -> Result<(), RagError> {
    for r in rows {
        validate_dim(r)?;
    }
    Ok(())
}

/// Deterministic, hermetic embedder for unit/integration tests: SHA-256(text) seeds an xorshift PRNG
/// that fills exactly [`EMBED_DIM`] f32 in [-1, 1], then L2-normalizes. Identical text → identical
/// vector (so tests can seed two tenants with the SAME vector to prove cross-tenant isolation). No
/// model, no network. Test-only (`cfg(test)`): prod always embeds through [`EngineEmbedder`].
#[cfg(test)]
pub struct StubEmbedder;

#[cfg(test)]
#[async_trait]
impl Embedder for StubEmbedder {
    async fn embed(
        &self,
        _caller: &EmbedCaller,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, RagError> {
        Ok(texts.iter().map(|t| stub_vector(t)).collect())
    }
}

#[cfg(test)]
fn stub_vector(text: &str) -> Vec<f32> {
    let digest = Sha256::digest(text.as_bytes());
    // seed the PRNG from the first 8 bytes of the digest (force odd/non-zero).
    let mut state = u64::from_le_bytes(digest[0..8].try_into().unwrap()) | 1;
    let mut v = Vec::with_capacity(EMBED_DIM);
    for _ in 0..EMBED_DIM {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let r = state.wrapping_mul(0x2545F491_4F6CDD1D);
        // top 53 bits → [0,1) → [-1,1]
        let unit = (r >> 11) as f64 / (1u64 << 53) as f64;
        v.push((unit as f32) * 2.0 - 1.0);
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

/// A stub that returns the WRONG dimensionality — exercises the [`validate_dim`] failure path.
#[cfg(test)]
pub struct WrongDimStubEmbedder(pub usize);

#[cfg(test)]
#[async_trait]
impl Embedder for WrongDimStubEmbedder {
    async fn embed(
        &self,
        _caller: &EmbedCaller,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, RagError> {
        Ok(texts.iter().map(|_| vec![0.0f32; self.0]).collect())
    }
}

/// Prod embedder: config-driven embedding via the sensei engine over a named chain. The model id
/// (default `mxbai-embed-large`, 1024-dim) + chain are operator config (no-hardcoded-ops); the same
/// `EngineEmbedder` serves whether the chain binds an in-process embedded model (feature
/// `embed-local`) or a cloud/ollama model.
pub struct EngineEmbedder {
    gw: Arc<gateway::Gateway>,
    pool: sqlx::PgPool,
    keys: Arc<TenantKeyCache>,
    /// The boot-checked chain, or the reason it is unavailable.
    chain: Result<EmbedChain, String>,
}

impl EngineEmbedder {
    pub fn new(
        gw: Arc<gateway::Gateway>,
        pool: sqlx::PgPool,
        keys: Arc<TenantKeyCache>,
        chain: Result<EmbedChain, String>,
    ) -> Self {
        Self {
            gw,
            pool,
            keys,
            chain,
        }
    }
}

#[async_trait]
impl Embedder for EngineEmbedder {
    async fn embed(
        &self,
        caller: &EmbedCaller,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, RagError> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        let _ = (caller.tenant, caller.subject, &self.pool, &self.keys);
        let chain = match &self.chain {
            Ok(c) => c.name.clone(),
            Err(reason) => return Err(RagError::Embed(reason.clone())),
        };
        // Config-driven: the named embedding chain binds the 1024-dim model (mxbai-embed-large),
        // whether that is an in-process embedded adapter (feature `embed-local`) or a cloud/ollama
        // model — no-hardcoded-ops. allow_fallback walks the chain's circuit-broken alternates.
        let req = InferenceRequest {
            capability: Capability::TextEmbed,
            model: None,
            router: None,
            chain: Some(chain),
            payload: Payload::Embed {
                texts: texts.to_vec(),
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: HashMap::new(),
            // SP-ROUTE-1: embeddings follow the chain's own order.
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            // gateway v0.17.0: no ledger session/project, and a candidate without a
            // `credentials` entry is served on the router's own key (the pre-v0.17 policy).
            session_id: None,
            project_id: None,
            credential_policy: Default::default(),
        };
        let resp = self
            .gw
            .execute(&req)
            .await
            .map_err(|e| RagError::Embed(e.to_string()))?;
        let rows = resp
            .embeddings
            .ok_or_else(|| RagError::Embed("engine returned no embeddings".into()))?;
        // THE enforcement point — the crate reads model output shape at runtime + does no check.
        validate_dims(&rows)?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use gateway::adapters::{AdapterRegistry, EmbedModel, Model};
    use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
    use gateway::types::config::{ChainEntry, ModelConfig, ModelPricing, Plane, RouterConfig};
    use gateway::types::cost::TokenUsage;
    use gateway::types::io::{EmbedRequest, EmbedResponse};
    use gateway::GatewayError;

    use crate::routes::retrieve::rag_error_response;

    fn caller() -> EmbedCaller {
        EmbedCaller {
            tenant: Uuid::nil(),
            subject: Uuid::nil(),
        }
    }

    /// A pool that reaches no database: any query fails, so no hold can ever be taken.
    fn unreachable_pool() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_lazy("postgresql://127.0.0.1:1/postgres")
            .expect("a lazy pool never connects up front")
    }

    fn no_keys() -> Arc<TenantKeyCache> {
        Arc::new(TenantKeyCache::new(None))
    }

    // No embed chain available at boot ⇒ every embed fails at once with the boot reason, mapped
    // to a 503 that names it — not a 500 "retrieval failed", and not a silent empty retrieval.
    #[tokio::test]
    async fn an_unavailable_embed_chain_fails_with_its_reason_as_a_503() {
        let gw = Arc::new(gateway::Gateway::new(
            Default::default(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        ));
        let reason = "embedding chain 'embedding-hosted' is not configured".to_string();
        let e = EngineEmbedder::new(gw, unreachable_pool(), no_keys(), Err(reason.clone()));
        let err = e
            .embed(&caller(), &["q".to_string()])
            .await
            .expect_err("no chain, no embedding");
        let (status, body) = rag_error_response(&err);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(
            body.contains("embedding unavailable") && body.contains(&reason),
            "{body}"
        );
    }

    /// A hosted embedding provider stand-in: 1024-dim rows, and 1000 input tokens of usage
    /// reported per call — so a priced model has a known cost to meter.
    struct FakeEmbedRouter;

    impl Model for FakeEmbedRouter {
        fn id(&self) -> &str {
            "fake-embed-router"
        }
    }

    #[async_trait]
    impl EmbedModel for FakeEmbedRouter {
        async fn embed(
            &self,
            _cfg: &RouterConfig,
            req: &EmbedRequest,
        ) -> Result<EmbedResponse, GatewayError> {
            Ok(EmbedResponse {
                embeddings: req.texts.iter().map(|_| vec![0.5; EMBED_DIM]).collect(),
                usage: Some(TokenUsage {
                    input_tokens: 1000,
                    output_tokens: 0,
                    total_tokens: 1000,
                    ..Default::default()
                }),
                degraded: false,
            })
        }
    }

    /// An engine with one priced embedding model ($0.10 per 1k input tokens) on the fake router,
    /// in a one-model chain `embed-test`.
    async fn priced_embed_engine() -> Arc<gateway::Gateway> {
        let mut cfg = GatewayConfig::default();
        cfg.routers.insert(
            "fake-embed-router".into(),
            RouterConfig {
                url: "http://fake-embed.invalid".into(),
                api_key_env: None,
                api_key: None,
                bearer_token: None,
                enabled: true,
                timeout_ms: None,
                headers: Default::default(),
                adapter: None,
            },
        );
        cfg.models.insert(
            "fake-embed".into(),
            ModelConfig {
                id: "fake-embed".into(),
                api_model_id: Some("fake-embed".into()),
                provider: "fake-embed-router".into(),
                capabilities: vec![Capability::TextEmbed],
                context_window: 8192,
                max_output_tokens: 0,
                pricing: Some(ModelPricing {
                    input_per_1k: 0.1,
                    output_per_1k: 0.0,
                    per_request: None,
                    cached_input_per_1k: None,
                    cache_write_per_1k: None,
                }),
                family: None,
                catalog: None,
                supports_structured_output: false,
                supports_tool_calling: false,
                supports_vision: false,
            },
        );
        cfg.chains.insert(
            "embed-test".into(),
            FallbackChainConfig {
                id: "embed-test".into(),
                capability: Capability::TextEmbed,
                models: vec![ChainEntry {
                    model: "fake-embed".into(),
                    router: Some("fake-embed-router".into()),
                    api_model_id: None,
                    priority: 1,
                    plane: Plane::Cloud,
                }],
                fallback_triggers: Vec::new(),
            },
        );
        let reg = AdapterRegistry::new();
        reg.register_embed(Arc::new(FakeEmbedRouter)).await;
        Arc::new(gateway::Gateway::new(
            cfg,
            reg,
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        ))
    }

    fn embed_test_chain() -> Result<EmbedChain, String> {
        Ok(EmbedChain {
            name: "embed-test".into(),
            model: "fake-embed".into(),
        })
    }

    /// A fresh tenant; with `cap`, an org root and its budget node (hard cap) — returns the node.
    async fn tenant_with_budget(pool: &sqlx::PgPool, cap: Option<f64>) -> (Uuid, Option<Uuid>) {
        let t = Uuid::new_v4();
        sqlx::query("insert into core.tenants (id,name,slug,modified_by) values ($1,'embed-meter',$2,'test')")
            .bind(t)
            .bind(format!("embed-meter-{t}"))
            .execute(pool)
            .await
            .unwrap();
        let Some(cap) = cap else { return (t, None) };
        sqlx::query(
            "insert into core.unit_levels (tenant_id, level, label) \
             select $1, v.level, v.label from (values (0,'Organization'),(1,'Department'), \
                                                (2,'Team'),(3,'Personal'),(4,'Service')) \
             as v(level, label) on conflict do nothing",
        )
        .bind(t)
        .execute(pool)
        .await
        .unwrap();
        let org: Uuid = sqlx::query_scalar(
            "insert into core.org_units (tenant_id, parent_id, level, name, is_personal, modified_by) \
             values ($1, null, 0, 'Organization', false, 'embed-meter') returning id",
        )
        .bind(t)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into governance.nodes (tenant_id, id, org_unit_id, cap_amount, enforcement, modified_by) \
             values ($1, $2, $2, $3::numeric, 'hard', 'embed-meter')",
        )
        .bind(t)
        .bind(org)
        .bind(cap)
        .execute(pool)
        .await
        .unwrap();
        (t, Some(org))
    }

    // Issue #68: an embedding is inference on a priced model, so it is metered like any other
    // call — reserved against the caller's budget node, committed at the engine's charge, and
    // recorded on the ledger attributed to that node.
    #[tokio::test]
    #[ignore = "requires a seeded torii database (DATABASE_URL)"]
    async fn an_embedding_is_metered_against_the_callers_budget() {
        let pool = seeded_pool().await;
        let (tenant, node) = tenant_with_budget(&pool, Some(10.0)).await;
        let node = node.unwrap();
        let e = EngineEmbedder::new(
            priced_embed_engine().await,
            pool.clone(),
            no_keys(),
            embed_test_chain(),
        );
        let caller = EmbedCaller {
            tenant,
            subject: Uuid::new_v4(), // no personal unit ⇒ resolves to the org root's node
        };
        let rows = e
            .embed(&caller, &["alpha".to_string(), "beta".to_string()])
            .await
            .expect("a metered embedding");
        assert_eq!(rows.len(), 2);

        let (spent, reserved): (f64, f64) = sqlx::query_as(
            "select spent_amount::float8, reserved_amount::float8 from governance.nodes \
              where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(node)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            (spent - 0.1).abs() < 1e-6,
            "1000 tokens at $0.10/1k, got {spent}"
        );
        assert_eq!(reserved, 0.0, "the hold is settled, not left reserved");

        let (cap, unit, cost, chain): (String, Option<Uuid>, f64, Option<String>) = sqlx::query_as(
            "select capability, org_unit_id, cost_actual::float8, chain_id \
               from metering.inference_calls where tenant_id = $1",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .expect("one ledger row for the embedding");
        assert_eq!(cap, "text_embed");
        assert_eq!(unit, Some(node));
        assert!((cost - 0.1).abs() < 1e-6, "{cost}");
        assert_eq!(chain.as_deref(), Some("embed-test"));
    }

    // Fail-closed: a caller with no budget node, or no headroom under a hard cap, gets no
    // embedding — and the route says so as a 402, not a 500.
    #[tokio::test]
    #[ignore = "requires a seeded torii database (DATABASE_URL)"]
    async fn an_embedding_without_budget_is_refused_as_a_402() {
        let pool = seeded_pool().await;
        for cap in [None, Some(0.000001)] {
            let (tenant, _) = tenant_with_budget(&pool, cap).await;
            let e = EngineEmbedder::new(
                priced_embed_engine().await,
                pool.clone(),
                no_keys(),
                embed_test_chain(),
            );
            let caller = EmbedCaller {
                tenant,
                subject: Uuid::new_v4(),
            };
            let err = e
                .embed(&caller, &["alpha".to_string()])
                .await
                .expect_err("no budget, no embedding");
            let (status, body) = rag_error_response(&err);
            assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "cap {cap:?}: {body}");
            let calls: i64 = sqlx::query_scalar(
                "select count(*) from metering.inference_calls where tenant_id = $1",
            )
            .bind(tenant)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(calls, 0, "nothing ran, nothing recorded");
        }
    }

    #[tokio::test]
    async fn stub_is_1024_deterministic_normalized() {
        let e = StubEmbedder;
        let a = e
            .embed(&caller(), &["hello world".to_string()])
            .await
            .unwrap();
        let b = e
            .embed(&caller(), &["hello world".to_string()])
            .await
            .unwrap();
        assert_eq!(a[0].len(), EMBED_DIM);
        assert_eq!(a, b, "deterministic across calls");
        let norm: f32 = a[0].iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-3, "L2-normalized, got {norm}");
    }

    #[test]
    fn validate_dim_rejects_wrong_sizes() {
        assert!(validate_dim(&vec![0.0; EMBED_DIM]).is_ok());
        for bad in [384usize, 768, 1536] {
            match validate_dim(&vec![0.0; bad]) {
                Err(RagError::Dim { expected, got }) => {
                    assert_eq!(expected, EMBED_DIM);
                    assert_eq!(got, bad);
                }
                other => panic!("expected Dim error for {bad}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn identical_text_same_vector_distinct_text_differs() {
        let e = StubEmbedder;
        let same = e
            .embed(
                &caller(),
                &["roadmap alpha".to_string(), "roadmap alpha".to_string()],
            )
            .await
            .unwrap();
        let dot: f32 = same[0].iter().zip(&same[1]).map(|(x, y)| x * y).sum();
        assert!(dot > 0.999, "identical text → cosine ~1, got {dot}");

        let diff = e
            .embed(&caller(), &["totally different content".to_string()])
            .await
            .unwrap();
        let dot2: f32 = same[0].iter().zip(&diff[0]).map(|(x, y)| x * y).sum();
        assert!(
            dot2.abs() < 0.2,
            "distinct text → near-orthogonal, got {dot2}"
        );
    }

    fn chain(id: &str, cap: Capability, members: &[(&str, &str)]) -> FallbackChainConfig {
        use gateway::types::config::{ChainEntry, Plane};
        FallbackChainConfig {
            id: id.into(),
            capability: cap,
            models: members
                .iter()
                .enumerate()
                .map(|(i, (router, model))| ChainEntry {
                    model: (*model).into(),
                    router: Some((*router).into()),
                    api_model_id: None,
                    priority: i as u8 + 1,
                    plane: Plane::Cloud,
                })
                .collect(),
            fallback_triggers: Vec::new(),
        }
    }

    fn dims(pairs: &[(&str, i64)]) -> HashMap<String, i64> {
        pairs.iter().map(|(m, d)| ((*m).to_string(), *d)).collect()
    }

    // The ready case: one model, declared by the catalog to emit exactly EMBED_DIM.
    #[test]
    fn an_embed_chain_whose_model_emits_1024_dims_is_ready() {
        let c = chain(
            "embedding-hosted",
            Capability::TextEmbed,
            &[("openrouter", "mistral-embed")],
        );
        let ready = check_embed_chain(
            "embedding-hosted",
            Some(&c),
            &dims(&[("mistral-embed", 1024)]),
        )
        .expect("a 1024-dim single-model chain is ready");
        assert_eq!(ready.name, "embedding-hosted");
        assert_eq!(ready.model, "mistral-embed");
    }

    // An operator naming a chain the catalog does not have must be told which one.
    #[test]
    fn a_missing_embed_chain_is_unavailable_and_says_which() {
        let err = check_embed_chain("embedding-hosted", None, &dims(&[])).unwrap_err();
        assert!(err.contains("embedding-hosted"), "{err}");
    }

    #[test]
    fn a_chain_for_another_capability_is_not_an_embed_chain() {
        let c = chain(
            "chat",
            Capability::TextChat,
            &[("anthropic", "claude-sonnet-4-5")],
        );
        let err = check_embed_chain("chat", Some(&c), &dims(&[])).unwrap_err();
        assert!(err.contains("embedding"), "{err}");
    }

    // Two models embed into two different vector spaces: a fallback from one to the other would
    // index or query with incomparable vectors and silently wreck retrieval. Refuse the chain.
    #[test]
    fn an_embed_chain_mixing_models_is_refused() {
        let c = chain(
            "embedding",
            Capability::TextEmbed,
            &[
                ("ollama", "mxbai-embed-large"),
                ("openrouter", "mistral-embed"),
            ],
        );
        let err = check_embed_chain(
            "embedding",
            Some(&c),
            &dims(&[("mxbai-embed-large", 1024), ("mistral-embed", 1024)]),
        )
        .unwrap_err();
        assert!(err.contains("one model"), "{err}");
    }

    // The same model on two routers is one vector space — a legitimate fallback.
    #[test]
    fn an_embed_chain_with_one_model_on_two_routers_is_ready() {
        let c = chain(
            "embedding",
            Capability::TextEmbed,
            &[
                ("openrouter", "mistral-embed"),
                ("mistral", "mistral-embed"),
            ],
        );
        assert!(
            check_embed_chain("embedding", Some(&c), &dims(&[("mistral-embed", 1024)])).is_ok()
        );
    }

    #[test]
    fn an_embed_chain_whose_model_declares_another_dim_is_refused() {
        let c = chain(
            "embedding",
            Capability::TextEmbed,
            &[("openai", "text-embedding-3-large")],
        );
        let err = check_embed_chain(
            "embedding",
            Some(&c),
            &dims(&[("text-embedding-3-large", 3072)]),
        )
        .unwrap_err();
        assert!(err.contains("3072") && err.contains("1024"), "{err}");
    }

    // No declared output dimension is not "probably fine": the index is vector(1024) and the
    // operator has to say what the model emits.
    #[test]
    fn an_embed_chain_whose_model_declares_no_dim_is_refused() {
        let c = chain(
            "embedding",
            Capability::TextEmbed,
            &[("openai", "text-embedding-ada-002")],
        );
        let err = check_embed_chain("embedding", Some(&c), &dims(&[])).unwrap_err();
        assert!(err.contains("output_dim"), "{err}");
    }

    async fn seeded_pool() -> sqlx::PgPool {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55322/postgres".into());
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .expect("connect to a seeded torii database")
    }

    // Issue #68: production runs no Ollama, so the seeded catalog must offer a hosted, priced,
    // 1024-dim embedding chain an operator can select — and the local chain must stay valid.
    #[tokio::test]
    #[ignore = "requires a seeded torii database (DATABASE_URL)"]
    async fn the_seeded_catalog_offers_a_hosted_1024_dim_embedding_chain() {
        let pool = seeded_pool().await;
        let cfg = torii_core::load_gateway_config(&pool).await.unwrap();

        let hosted = resolve_embed_chain(&pool, &cfg, "embedding-hosted")
            .await
            .expect("the hosted embedding chain is ready");
        let entry = &cfg.chains["embedding-hosted"].models[0];
        assert_eq!(entry.plane, gateway::types::config::Plane::Cloud);
        assert_ne!(entry.router.as_deref(), Some("ollama"));
        let pricing = cfg.models[&hosted.model]
            .pricing
            .as_ref()
            .expect("the hosted model is priced");
        assert!(
            pricing.input_per_1k > 0.0,
            "a hosted embed model is metered, not free"
        );

        let local = resolve_embed_chain(&pool, &cfg, "embedding")
            .await
            .expect("the local embedding chain is still ready");
        assert_eq!(local.model, "mxbai-embed-large");
    }

    #[tokio::test]
    async fn wrong_dim_stub_fails_validation() {
        let rows = WrongDimStubEmbedder(768)
            .embed(&caller(), &["x".to_string()])
            .await
            .unwrap();
        assert!(matches!(
            validate_dims(&rows),
            Err(RagError::Dim { got: 768, .. })
        ));
    }
}

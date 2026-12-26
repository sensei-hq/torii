//! C5 · embedding — the single mock↔prod seam.
//!
//! [`EngineEmbedder`] is the prod path: config-driven embedding via the sensei engine's `TextEmbed`
//! capability over a named chain (model id + chain are operator config — no-hardcoded-ops).
//! `StubEmbedder` (test-only) is the deterministic, hermetic test path (no model, no network). [`validate_dim`]
//! is THE enforcement layer: the crate reads the model's output shape at runtime and performs no
//! dimension check, so a mis-configured (non-1024-dim) model is caught here — fail-closed — rather
//! than corrupting the `vector(1024)` index.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use gateway::store::{CallStatus, GatewayStore, InferenceCall};
use gateway::types::{
    capability::Capability,
    config::{FallbackChainConfig, GatewayConfig, ModelPricing},
    request::{InferenceRequest, Payload},
};
#[cfg(test)]
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{RagError, EMBED_DIM};
use crate::state::TenantKeyCache;
use crate::store::PgGatewayStore;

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
#[derive(Debug, Clone)]
pub struct EmbedChain {
    /// The chain name (`TORII_EMBED_CHAIN`).
    pub name: String,
    /// The one model every step of the chain runs — recorded on each ingested document.
    pub model: String,
    /// That model's catalog pricing, which sizes each embedding's budget hold.
    pub pricing: Option<ModelPricing>,
    /// How much one embedding request to that model may carry.
    pub batch: EmbedBatchLimits,
}

/// Fallback for [`EmbedBatchLimits::max_inputs`] when the catalog declares none.
pub const DEFAULT_MAX_BATCH_INPUTS: usize = 64;
/// Fallback for [`EmbedBatchLimits::max_tokens`] when the catalog declares none.
pub const DEFAULT_MAX_BATCH_TOKENS: u64 = 8192;

/// The most one embedding request may carry: how many texts, and how many tokens in all (counted
/// at the worst case, [`max_tokens`]). Hosted providers cap a request's total tokens (Mistral
/// refuses "too many tokens overall, split into more batches"), and the engine posts every text
/// of a call in one request, so a document's chunks are sent in batches within these limits.
/// Operator config: `max_batch_inputs` / `max_batch_tokens` on the model's catalog `embedding`
/// capability row; the consts above are only the fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbedBatchLimits {
    pub max_inputs: usize,
    pub max_tokens: u64,
}

impl Default for EmbedBatchLimits {
    fn default() -> Self {
        Self {
            max_inputs: DEFAULT_MAX_BATCH_INPUTS,
            max_tokens: DEFAULT_MAX_BATCH_TOKENS,
        }
    }
}

/// Split `texts` into consecutive request-sized batches within `limits`. A single text over the
/// token limit still goes, alone: splitting one text would change its embedding, and the model's
/// context window is the provider's to enforce.
fn batches(texts: &[String], limits: EmbedBatchLimits) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let (mut start, mut tokens) = (0, 0u64);
    for (i, t) in texts.iter().enumerate() {
        let n = max_tokens(t);
        if i > start && (i - start >= limits.max_inputs || tokens + n > limits.max_tokens) {
            out.push(start..i);
            (start, tokens) = (i, 0);
        }
        tokens += n;
    }
    if start < texts.len() {
        out.push(start..texts.len());
    }
    out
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
            pricing: None,
            batch: EmbedBatchLimits::default(),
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
/// on the `embedding` capability), and read the model's batch limits from the same row
/// (`max_batch_inputs` / `max_batch_tokens`, falling back to [`EmbedBatchLimits::default`]).
pub async fn resolve_embed_chain(
    pool: &sqlx::PgPool,
    config: &GatewayConfig,
    name: &str,
) -> Result<EmbedChain, String> {
    let chain = config.chains.get(name);
    let models: Vec<String> = chain
        .map(|c| c.models.iter().map(|e| e.model.clone()).collect())
        .unwrap_or_default();
    let rows: Vec<(String, i64, Option<i64>, Option<i64>)> = sqlx::query_as(
        "select m.full_name::text, (mc.capability_details->>'output_dim')::bigint, \
                (mc.capability_details->>'max_batch_inputs')::bigint, \
                (mc.capability_details->>'max_batch_tokens')::bigint \
           from catalog.models m \
           join catalog.model_capabilities mc on mc.model_id = m.id and mc.supported \
           join catalog.capability_types c on c.id = mc.capability_id and c.name = 'embedding' \
          where m.full_name = any($1) and mc.capability_details ? 'output_dim'",
    )
    .bind(&models)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("embedding chain '{name}': catalog lookup failed: {e}"))?;
    let dims = rows.iter().map(|(m, d, ..)| (m.clone(), *d)).collect();
    let mut ready = check_embed_chain(name, chain, &dims)?;
    if let Some((_, _, inputs, tokens)) = rows.iter().find(|(m, ..)| *m == ready.model) {
        let positive = |key: &str, v: Option<i64>| match v {
            Some(n) if n <= 0 => Err(format!(
                "embedding model '{}' (chain '{name}') declares {key} {n}; it must be positive",
                ready.model
            )),
            v => Ok(v),
        };
        let fallback = EmbedBatchLimits::default();
        ready.batch = EmbedBatchLimits {
            max_inputs: positive("max_batch_inputs", *inputs)?
                .map_or(fallback.max_inputs, |n| n as usize),
            max_tokens: positive("max_batch_tokens", *tokens)?
                .map_or(fallback.max_tokens, |n| n as u64),
        };
    }
    ready.pricing = config
        .models
        .get(&ready.model)
        .and_then(|m| m.pricing.clone());
    Ok(ready)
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
///
/// An embedding has no tenant to charge a platform allowance to (DECISIONS §12 (c)), so it is
/// never served on the operator's provider keys: the routers the operator allowance covers
/// (`operator_routers`) are excluded from every embedding call.
pub struct EngineEmbedder {
    gw: Arc<gateway::Gateway>,
    pool: sqlx::PgPool,
    keys: Arc<TenantKeyCache>,
    /// The boot-checked chain, or the reason it is unavailable.
    chain: Result<EmbedChain, String>,
    /// Routers the operator allowance covers: excluded per call for routers the tenant
    /// has no credential of its own for (embeddings charge the tenant's budget hold,
    /// never the platform allowance).
    operator_routers: Vec<String>,
}

impl EngineEmbedder {
    pub fn new(
        gw: Arc<gateway::Gateway>,
        pool: sqlx::PgPool,
        keys: Arc<TenantKeyCache>,
        chain: Result<EmbedChain, String>,
        operator_routers: Vec<String>,
    ) -> Self {
        Self {
            gw,
            pool,
            keys,
            chain,
            operator_routers,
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
        // No chain passed the boot check \u21d2 fail at once with its reason (a 503 on the
        // routes, a `failed` status_reason on ingest) \u2014 never a silent empty retrieval.
        let chain = self
            .chain
            .as_ref()
            .map_err(|reason| RagError::Unavailable(reason.clone()))?;
        let mut rows = Vec::with_capacity(texts.len());
        for batch in batches(texts, chain.batch) {
            rows.extend(self.embed_batch(chain, caller, &texts[batch]).await?);
        }
        Ok(rows)
    }
}

impl EngineEmbedder {
    /// One embedding request: its own budget hold, engine call, commit and ledger row.
    async fn embed_batch(
        &self,
        chain: &EmbedChain,
        caller: &EmbedCaller,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, RagError> {
        // 1. Budget (fail-closed, like every metered call): the caller's node, and a hold
        //    sized from the chain model's own input price over the worst-case token count.
        let node = crate::budgets::resolve_node(&self.pool, caller.tenant, caller.subject)
            .await
            .map_err(budget_error)?;
        let hold = crate::budgets::reserve(
            &self.pool,
            caller.tenant,
            node,
            reserve_usd(chain, texts),
            None,
        )
        .await
        .map_err(budget_error)?;
        let reservation_id = hold.id();
        let held = hold.amount();

        // 2. The embedding, on the chain (config-driven \u2014 no-hardcoded-ops), served on
        //    the caller tenant's BYOK credentials where it has them.
        let mut req = InferenceRequest {
            capability: Capability::TextEmbed,
            model: None,
            router: None,
            chain: Some(chain.name.clone()),
            payload: Payload::Embed {
                texts: texts.to_vec(),
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            // One model per chain (check_embed_chain), so a fallback stays in one vector space.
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
        crate::state::apply_tenant_credentials(&self.keys, caller.tenant, &mut req).await;
        // Operator routers the tenant has no credential of its own for are excluded:
        // the tenant budget hold above is what pays, never the platform allowance.
        let exclude: Vec<String> = self
            .operator_routers
            .iter()
            .filter(|r| !req.credentials.contains_key(*r))
            .cloned()
            .collect();
        crate::keys::TenantRouterPolicy::exclude(&mut req, &exclude);

        let start = std::time::Instant::now();
        let gw = self.gw.clone();
        let resp = hold
            .run(async move { gw.execute(&req).await }, move |r| {
                crate::routes::chat::metered_cost(r, held)
            })
            .await
            .map_err(|e| RagError::Embed(e.to_string()))?;

        // 3. Record the call on the ledger attributed to the caller's node \u2014 an
        //    embedding IS inference. (The hold committed its metered cost via `run`.)
        let cost = resp.actual_cost.as_ref().map(|c| c.total_cost);
        let charged = resp
            .attribution
            .as_ref()
            .map(|a| a.charged_usd_micros as f64 / 1_000_000.0)
            .or(cost)
            .unwrap_or(0.0);
        let call = InferenceCall {
            id: resp
                .attribution
                .as_ref()
                .map(|a| a.call_id)
                .unwrap_or_else(Uuid::new_v4),
            session_id: None,
            project_id: None,
            subject_id: Some(node),
            tier: Some("embedding".to_string()),
            capability: Capability::TextEmbed,
            chain_id: Some(chain.name.clone()),
            adapter: resp
                .attempts
                .last()
                .map(|a| a.adapter.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            model: resp.model.clone().unwrap_or_else(|| chain.model.clone()),
            api_model_id: resp.attempts.last().map(|a| a.api_model_id.clone()),
            input_tokens: resp.usage.as_ref().map(|u| u.input_tokens),
            output_tokens: resp.usage.as_ref().map(|u| u.output_tokens),
            cost_usd: cost.unwrap_or(charged),
            cost_estimated: resp.estimated_cost.as_ref().map(|e| e.estimated),
            duration_ms: start.elapsed().as_millis() as u64,
            status: if resp.success {
                CallStatus::Success
            } else {
                CallStatus::Failed
            },
            error_type: None,
            fallback_sequence: resp.attempts.len().min(u8::MAX as usize) as u8,
            run_id: None,
            recorded_at: chrono::Utc::now(),
            credential_source: resp.attribution.as_ref().and_then(|a| a.credential_source),
            caller_id: Some(caller.subject),
            cost_basis: resp.attribution.as_ref().map(|a| a.cost_basis),
            charged_usd_micros: resp.attribution.as_ref().map(|a| a.charged_usd_micros),
            reservations: vec![reservation_id],
        };
        let store = PgGatewayStore {
            pool: self.pool.clone(),
            tenant_id: caller.tenant,
        };
        if let Err(e) = store.insert_inference_call(&call).await {
            tracing::warn!("rag embed: ledger write failed: {e}");
        }

        let rows = resp
            .embeddings
            .ok_or_else(|| RagError::Embed("engine returned no embeddings".into()))?;
        // THE enforcement point \u2014 the crate reads model output shape at runtime + does no check.
        validate_dims(&rows)?;
        Ok(rows)
    }
}

/// A budget refusal as a RAG error: no node or no headroom is the caller's budget (a 402);
/// a database fault is a database fault.
fn budget_error(e: crate::budgets::BudgetError) -> RagError {
    match e {
        crate::budgets::BudgetError::NoNode => {
            RagError::Budget("no budget node for caller — access denied".into())
        }
        crate::budgets::BudgetError::Exceeded => {
            RagError::Budget("budget cap reached — embedding refused".into())
        }
        crate::budgets::BudgetError::Db(e) => RagError::Db(e),
    }
}

/// Special tokens a tokenizer may add to one input (BOS/EOS and the like), on top of its text.
const SPECIAL_TOKENS_PER_TEXT: u64 = 4;

/// The most tokens `text` can cost on any tokenizer: one per byte plus its special tokens. Every
/// token covers at least one byte — a byte-level BPE token, or a SentencePiece byte-fallback
/// token — so no tokenizer's real count can exceed this. (A byte in three is the typical English
/// count, not a bound: digits split one per token, and rare Unicode falls back to bytes.)
fn max_tokens(text: &str) -> u64 {
    text.len() as u64 + SPECIAL_TOKENS_PER_TEXT
}

/// The hold for embedding `texts` on `chain`: the worst-case token count ([`max_tokens`]) at the
/// chain model's input price, plus its per-request fee. The hold bounds the charge, because
/// commit adds the actual charge without a cap check: a hold below it would spend past a hard
/// cap. An unpriced model reserves the conservative worst case instead.
fn reserve_usd(chain: &EmbedChain, texts: &[String]) -> f64 {
    let tokens: u64 = texts.iter().map(|t| max_tokens(t)).sum();
    match &chain.pricing {
        Some(p) => tokens as f64 / 1000.0 * p.input_per_1k + p.per_request.unwrap_or(0.0),
        None => crate::budgets::estimate(tokens.min(u32::MAX as u64) as u32, 0),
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
        let e = EngineEmbedder::new(
            gw,
            unreachable_pool(),
            no_keys(),
            Err(reason.clone()),
            vec![],
        );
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

    /// A provider whose tokenizer is as bad as one token per byte (digits split one per token,
    /// rare Unicode on byte fallback) — the usage a SentencePiece model can report.
    struct BytePerTokenRouter;

    impl Model for BytePerTokenRouter {
        fn id(&self) -> &str {
            "fake-embed-router"
        }
    }

    #[async_trait]
    impl EmbedModel for BytePerTokenRouter {
        async fn embed(
            &self,
            _cfg: &RouterConfig,
            req: &EmbedRequest,
        ) -> Result<EmbedResponse, GatewayError> {
            let bytes: u32 = req.texts.iter().map(|t| t.len() as u32).sum();
            Ok(EmbedResponse {
                embeddings: req.texts.iter().map(|_| vec![0.5; EMBED_DIM]).collect(),
                usage: Some(TokenUsage {
                    input_tokens: bytes,
                    output_tokens: 0,
                    total_tokens: bytes,
                    ..Default::default()
                }),
                degraded: false,
            })
        }
    }

    /// An engine with one priced embedding model ($0.10 per 1k input tokens) on the fake router,
    /// in a one-model chain `embed-test`.
    async fn priced_embed_engine() -> Arc<gateway::Gateway> {
        embed_engine_on(Arc::new(FakeEmbedRouter)).await
    }

    /// [`priced_embed_engine`], served by `router` instead of [`FakeEmbedRouter`].
    async fn embed_engine_on(router: Arc<dyn EmbedModel>) -> Arc<gateway::Gateway> {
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
                plane: Plane::Cloud,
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
        reg.register_embed(router).await;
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
            pricing: Some(ModelPricing {
                input_per_1k: 0.1,
                output_per_1k: 0.0,
                per_request: None,
                cached_input_per_1k: None,
                cache_write_per_1k: None,
            }),
            batch: EmbedBatchLimits::default(),
        })
    }

    /// A provider that refuses a request over `max_inputs` texts or `max_bytes` bytes in all —
    /// as hosted Mistral refuses "too many tokens overall" — and otherwise answers each text with
    /// a row whose every value is that text's length, so the caller can check rows keep order.
    /// Usage is one token per byte.
    struct BatchCappedRouter {
        max_inputs: usize,
        max_bytes: usize,
    }

    impl Model for BatchCappedRouter {
        fn id(&self) -> &str {
            "fake-embed-router"
        }
    }

    #[async_trait]
    impl EmbedModel for BatchCappedRouter {
        async fn embed(
            &self,
            _cfg: &RouterConfig,
            req: &EmbedRequest,
        ) -> Result<EmbedResponse, GatewayError> {
            let bytes: usize = req.texts.iter().map(|t| t.len()).sum();
            if req.texts.len() > self.max_inputs || bytes > self.max_bytes {
                return Err(GatewayError::ProviderError {
                    adapter: "fake-embed-router".into(),
                    message: "too many tokens overall, split into more batches".into(),
                    status: Some(400),
                });
            }
            Ok(EmbedResponse {
                embeddings: req
                    .texts
                    .iter()
                    .map(|t| vec![t.len() as f32; EMBED_DIM])
                    .collect(),
                usage: Some(TokenUsage {
                    input_tokens: bytes as u32,
                    output_tokens: 0,
                    total_tokens: bytes as u32,
                    ..Default::default()
                }),
                degraded: false,
            })
        }
    }

    // A document's chunks can outgrow one provider request (hosted Mistral caps a request's total
    // tokens), so EngineEmbedder sends them in batches within the chain's limits — each batch
    // metered with its own hold and ledger row — and returns the rows in the texts' order.
    #[tokio::test]
    #[ignore = "requires a seeded torii database (DATABASE_URL)"]
    async fn texts_over_one_request_are_embedded_in_batches_in_order() {
        let pool = seeded_pool().await;
        let (tenant, node) = tenant_with_budget(&pool, Some(10.0)).await;
        let node = node.unwrap();
        let mut chain = embed_test_chain().unwrap();
        chain.batch = EmbedBatchLimits {
            max_inputs: 4,
            max_tokens: 3000,
        };
        let e = EngineEmbedder::new(
            embed_engine_on(Arc::new(BatchCappedRouter {
                max_inputs: 4,
                max_bytes: 3000,
            }))
            .await,
            pool.clone(),
            no_keys(),
            Ok(chain),
            vec![],
        );
        let texts: Vec<String> = (0..10).map(|i| "x".repeat(500 + i)).collect();
        let caller = EmbedCaller {
            tenant,
            subject: Uuid::new_v4(),
        };
        let rows = e
            .embed(&caller, &texts)
            .await
            .expect("embedded in batches the provider accepts");
        assert_eq!(rows.len(), texts.len());
        for (row, text) in rows.iter().zip(&texts) {
            assert_eq!(row[0], text.len() as f32, "rows keep the texts' order");
        }

        let (spent, reserved): (f64, f64) = sqlx::query_as(
            "select spent_amount::float8, reserved_amount::float8 from governance.nodes \
              where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(node)
        .fetch_one(&pool)
        .await
        .unwrap();
        let bytes: usize = texts.iter().map(|t| t.len()).sum();
        assert!(
            (spent - bytes as f64 / 1000.0 * 0.1).abs() < 1e-6,
            "every batch is charged, got {spent}"
        );
        assert_eq!(reserved, 0.0, "every batch's hold is settled");
        let calls: i64 = sqlx::query_scalar(
            "select count(*) from metering.inference_calls where tenant_id = $1",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(calls, 3, "4 + 4 + 2 texts: one ledger row per request");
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
            vec![],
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
                vec![],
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

    // A hard cap holds even when the provider's tokenizer reports one token per byte: the hold
    // must cover the worst real count, because commit adds the actual charge unchecked. 3000
    // digits held at a byte in three would hold $0.1001 and charge $0.30 on a cap of the
    // smaller amount; the embedding must be refused instead, or fit under the cap.
    #[tokio::test]
    #[ignore = "requires a seeded torii database (DATABASE_URL)"]
    async fn an_embedding_never_overspends_a_hard_cap_whatever_the_tokenizer() {
        let pool = seeded_pool().await;
        let text = "7".repeat(3000);
        let len_over_3_hold = (3000.0 / 3.0 + 1.0) / 1000.0 * 0.1;
        let (tenant, node) = tenant_with_budget(&pool, Some(len_over_3_hold)).await;
        let node = node.unwrap();
        let e = EngineEmbedder::new(
            embed_engine_on(Arc::new(BytePerTokenRouter)).await,
            pool.clone(),
            no_keys(),
            embed_test_chain(),
            vec![],
        );
        let caller = EmbedCaller {
            tenant,
            subject: Uuid::new_v4(),
        };
        let outcome = e.embed(&caller, &[text]).await;
        let (spent, cap): (f64, f64) = sqlx::query_as(
            "select spent_amount::float8, cap_amount::float8 from governance.nodes \
              where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(node)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            spent <= cap + 1e-9,
            "spent {spent} over the hard cap {cap} (outcome {:?})",
            outcome.map(|r| r.len())
        );
    }

    /// Embeddings charge the caller's budget hold, never the platform allowance, so they
    /// are never served on the operator's provider keys: an embedding chain that starts
    /// on a router the operator allows walks on to a router that needs no key.
    /// (Combined #68+allowance semantics: DB-backed like the other metered-embed tests.)
    #[tokio::test]
    #[ignore = "requires a seeded torii database (DATABASE_URL)"]
    async fn embeddings_are_never_served_on_operator_keys() {
        use crate::keys::tests::{calls, engine, CLOUD, LOCAL};
        let pool = seeded_pool().await;
        let (tenant, _node) = tenant_with_budget(&pool, Some(10.0)).await;
        let (gw, policy, seen) =
            engine(&[CLOUD, LOCAL], &crate::keys::OperatorKeyAllowance::All).await;
        let e = EngineEmbedder::new(
            Arc::new(gw),
            pool.clone(),
            no_keys(),
            Ok(EmbedChain {
                name: "embedding".into(),
                model: "cloud-model".into(),
                pricing: None,
                batch: EmbedBatchLimits::default(),
            }),
            policy.operator_served(),
        );
        let caller = EmbedCaller {
            tenant,
            subject: Uuid::new_v4(),
        };
        let rows = e
            .embed(&caller, &["hello".to_string()])
            .await
            .expect("served on the keyless router");

        assert_eq!(rows.len(), 1);
        assert_eq!(calls(&seen, CLOUD), 0, "no embedding on the operator's key");
        assert_eq!(calls(&seen, LOCAL), 1);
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

    // Batches are consecutive, within both limits (tokens counted at the worst case, a byte each
    // plus the special tokens), and a single text over the token limit still goes, alone.
    #[test]
    fn batches_respect_both_limits_and_keep_order() {
        let texts =
            |lens: &[usize]| -> Vec<String> { lens.iter().map(|n| "a".repeat(*n)).collect() };
        let limits = EmbedBatchLimits {
            max_inputs: 3,
            max_tokens: 100,
        };
        // Tokens per text = len + SPECIAL_TOKENS_PER_TEXT (4).
        assert_eq!(batches(&texts(&[]), limits), Vec::<Range<usize>>::new());
        assert_eq!(
            batches(&texts(&[10, 10, 10, 10, 10]), limits),
            vec![0..3, 3..5]
        );
        assert_eq!(batches(&texts(&[46, 46, 46]), limits), vec![0..2, 2..3]);
        assert_eq!(
            batches(&texts(&[10, 500, 10]), limits),
            vec![0..1, 1..2, 2..3]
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
        // Mistral caps a request at ~16k tokens; the catalog says so, and the gateway reads it.
        assert_eq!(
            hosted.batch,
            EmbedBatchLimits {
                max_inputs: 128,
                max_tokens: 16000,
            },
            "the hosted chain's batch limits come from its catalog row"
        );

        let local = resolve_embed_chain(&pool, &cfg, "embedding")
            .await
            .expect("the local embedding chain is still ready");
        assert_eq!(local.model, "mxbai-embed-large");
        assert_eq!(
            local.batch,
            EmbedBatchLimits::default(),
            "no declared limits ⇒ the fallbacks"
        );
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

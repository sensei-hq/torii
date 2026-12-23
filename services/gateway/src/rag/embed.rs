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
    request::{InferenceRequest, Payload},
};
#[cfg(test)]
use sha2::{Digest, Sha256};

use super::{RagError, EMBED_DIM};

/// Produces embeddings for a batch of texts. Output dimensionality is the fixed [`EMBED_DIM`]
/// contract, enforced by [`validate_dims`] — not a per-embedder property.
#[async_trait]
pub trait Embedder: Send + Sync {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagError>;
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
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagError> {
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
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagError> {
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
    chain: String,
    operator_routers: Vec<String>,
}

impl EngineEmbedder {
    pub fn new(gw: Arc<gateway::Gateway>, chain: String, operator_routers: Vec<String>) -> Self {
        Self {
            gw,
            chain,
            operator_routers,
        }
    }
}

#[async_trait]
impl Embedder for EngineEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagError> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        // Config-driven: the named embedding chain binds the 1024-dim model (mxbai-embed-large),
        // whether that is an in-process embedded adapter (feature `embed-local`) or a cloud/ollama
        // model — no-hardcoded-ops. allow_fallback walks the chain's circuit-broken alternates.
        let mut req = InferenceRequest {
            capability: Capability::TextEmbed,
            model: None,
            router: None,
            chain: Some(self.chain.clone()),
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
        crate::keys::TenantRouterPolicy::exclude(&mut req, &self.operator_routers);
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

    /// RAG embeddings carry no tenant to charge a platform allowance to, so they are never
    /// served on the operator's provider keys: an embedding chain that starts on a router the
    /// operator allows walks on to a router that needs no key.
    #[tokio::test]
    async fn embeddings_are_never_served_on_operator_keys() {
        use crate::keys::tests::{calls, engine, CLOUD, LOCAL};
        let (gw, policy, seen) =
            engine(&[CLOUD, LOCAL], &crate::keys::OperatorKeyAllowance::All).await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://postgres:postgres@127.0.0.1:1/postgres")
            .expect("a lazy pool never connects up front");
        let state = crate::state::test_state(
            pool,
            Arc::new(gw),
            policy,
            crate::state::TenantKeyCache::new(None),
            true,
        );

        let rows = state
            .ingestor
            .embedder
            .embed(&["hello".to_string()])
            .await
            .expect("served on the keyless router");

        assert_eq!(rows.len(), 1);
        assert_eq!(calls(&seen, CLOUD), 0, "no embedding on the operator's key");
        assert_eq!(calls(&seen, LOCAL), 1);
    }

    #[tokio::test]
    async fn stub_is_1024_deterministic_normalized() {
        let e = StubEmbedder;
        let a = e.embed(&["hello world".to_string()]).await.unwrap();
        let b = e.embed(&["hello world".to_string()]).await.unwrap();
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
            .embed(&["roadmap alpha".to_string(), "roadmap alpha".to_string()])
            .await
            .unwrap();
        let dot: f32 = same[0].iter().zip(&same[1]).map(|(x, y)| x * y).sum();
        assert!(dot > 0.999, "identical text → cosine ~1, got {dot}");

        let diff = e
            .embed(&["totally different content".to_string()])
            .await
            .unwrap();
        let dot2: f32 = same[0].iter().zip(&diff[0]).map(|(x, y)| x * y).sum();
        assert!(
            dot2.abs() < 0.2,
            "distinct text → near-orthogonal, got {dot2}"
        );
    }

    #[tokio::test]
    async fn wrong_dim_stub_fails_validation() {
        let rows = WrongDimStubEmbedder(768)
            .embed(&["x".to_string()])
            .await
            .unwrap();
        assert!(matches!(
            validate_dims(&rows),
            Err(RagError::Dim { got: 768, .. })
        ));
    }
}

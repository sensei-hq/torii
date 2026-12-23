use std::sync::Arc;

use gateway::types::capability::Capability;
use gateway::types::request::{InferenceRequest, InferenceResponse, Message, MessageRole, Payload};
use gateway::{Gateway, GatewayError};

// ── Serde contract types (match the frontend's InferResult / ModelInfo) ──────

#[derive(serde::Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(serde::Deserialize)]
pub struct InferArgs {
    pub messages: Vec<ChatMessage>,
    pub model: Option<String>,
    pub system: Option<String>,
    pub max_tokens: Option<u32>,
}

#[derive(serde::Serialize)]
pub struct InferResult {
    pub content: String,
    pub model: Option<String>,
    pub plane: String, // always "local" for the embedded engine
    pub cost_usd: f64, // 0.0 for local inference
    pub duration_ms: u64,
}

#[derive(serde::Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub local: bool,
}

// ── Commands ─────────────────────────────────────────────────────────────────

/// Run a text-chat inference request through the embedded in-process engine.
///
/// The frontend invokes this as `invoke('infer', { args: { messages, ... } })`.
/// The single `args` param maps directly to the JS key by Tauri's convention.
#[tauri::command]
pub async fn infer(
    state: tauri::State<'_, Arc<Gateway>>,
    args: InferArgs,
) -> Result<InferResult, String> {
    let messages: Vec<Message> = args
        .messages
        .iter()
        .map(|m| {
            let role = match m.role.as_str() {
                "system" => MessageRole::System,
                "assistant" => MessageRole::Assistant,
                "tool" => MessageRole::Tool,
                _ => MessageRole::User,
            };
            Message::text(role, m.content.clone())
        })
        .collect();

    // Default to the user's persisted choice (falls back to "gemma2:2b" when
    // unset) — see `commands::models::{set_default_model, read_default}`.
    let model = args
        .model
        .unwrap_or_else(crate::commands::models::read_default);
    let start = std::time::Instant::now();
    let response = local_chat_turn(&state, messages, model, args.system, args.max_tokens)
        .await
        .map_err(|e| e.to_string())?;
    let duration_ms = start.elapsed().as_millis() as u64;

    Ok(InferResult {
        content: response.content.unwrap_or_default(),
        model: response.model,
        plane: "local".into(),
        cost_usd: 0.0,
        duration_ms,
    })
}

/// Run one local chat turn on `model` through the embedded engine.
async fn local_chat_turn(
    gw: &Gateway,
    messages: Vec<Message>,
    model: String,
    system: Option<String>,
    max_tokens: Option<u32>,
) -> Result<InferenceResponse, GatewayError> {
    crate::gateway::ensure_local_model(gw, &model).await?;
    let req = local_chat_request(messages, model, system, max_tokens);
    gw.execute(&req).await
}

/// The engine request for one local chat turn on `model`.
///
/// A direct `embedded-llama` + `model` call: gateway v0.17.0 refuses `chain` + `model`
/// without a `router` (it used to walk `local-chat` and send `model` to the same
/// in-process adapter). The direct call needs `model` in the engine config, which
/// [`local_chat_turn`] ensures first.
fn local_chat_request(
    messages: Vec<Message>,
    model: String,
    system: Option<String>,
    max_tokens: Option<u32>,
) -> InferenceRequest {
    InferenceRequest {
        capability: Capability::TextChat,
        model: Some(model),
        router: Some("embedded-llama".into()),
        chain: None,
        payload: Payload::Chat {
            messages,
            system,
            max_tokens: max_tokens.or(Some(1024)),
            temperature: None,
            tools: Vec::new(),
            // gateway v0.15.0 (gh#97): no output constraint, tool forcing or sampling overrides.
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            // gateway v0.17.0 (gh#203): no prompt caching, no provider thinking.
            cacheable: false,
            thinking: None,
        },
        budget: None,
        // MIG-3 (v0.4.6): AUTH/panel/consensus addressing — unused on the local plane.
        auth: None,
        // SP-ROUTE-1: a direct call has one candidate; no routing preferences.
        routing: None,
        panel: None,
        consensus: None,
        // Local plane: keep the prior walk-the-chain fallback behaviour; embedded local
        // models take no per-call provider credentials.
        allow_fallback: true,
        credentials: Default::default(),
        // gateway v0.15.0: the engine generates the correlation id; the router's own
        // timeout (120s, `baseline_local_config`) bounds the call.
        correlation_id: None,
        timeout_ms: None,
        // gateway v0.17.0: no ledger session/project, and a candidate without a
        // `credentials` entry is served on the router's own key (the pre-v0.17 policy).
        session_id: None,
        project_id: None,
        credential_policy: Default::default(),
    }
}

/// List all models configured in the embedded gateway.
#[tauri::command]
pub async fn list_models(state: tauri::State<'_, Arc<Gateway>>) -> Result<Vec<ModelInfo>, String> {
    let models = state.list_models().await.map_err(|e| e.to_string())?;
    let result = models
        .into_iter()
        .filter_map(|v| {
            let id = v["id"].as_str().map(|s| s.to_string())?;
            Some(ModelInfo {
                name: id.clone(),
                id,
                local: true,
            })
        })
        .collect();
    Ok(result)
}

/// Return the gateway's configuration and adapter status.
#[tauri::command]
pub async fn gateway_status(
    state: tauri::State<'_, Arc<Gateway>>,
) -> Result<serde_json::Value, String> {
    let configured = state.is_configured().await;
    let adapters = state.list_adapters().await;
    Ok(serde_json::json!({
        "configured": configured,
        "adapters": adapters,
    }))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use gateway::adapters::AdapterRegistry;
    use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
    use gateway::types::request::{Message, MessageRole};
    use gateway::{Gateway, GatewayError};

    fn hello() -> Vec<Message> {
        vec![Message::text(
            MessageRole::User,
            "Reply with the single word: hello",
        )]
    }

    /// gateway v0.17.0 refuses a request carrying `chain` and `model` and no `router`
    /// (`InvalidRequest`, before selection). With no adapter registered the engine can only
    /// fail, but it must fail for want of an adapter — never refuse the request's shape.
    #[tokio::test]
    async fn a_chat_turn_on_the_chosen_model_is_a_request_the_engine_accepts() {
        let gw = Gateway::new(
            crate::gateway::baseline_local_config(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        let req = super::local_chat_request(hello(), "gemma2:2b".into(), None, Some(8));
        let err = gw
            .execute(&req)
            .await
            .expect_err("no adapter is registered, so the turn cannot be served");
        assert!(
            !matches!(err, GatewayError::InvalidRequest { .. }),
            "the engine refused the request itself: {err}"
        );
    }

    /// Any model the user has installed — not only the baseline `gemma2:2b` — must reach the
    /// adapter: a direct call needs the model in the engine config (gateway v0.17.0 refuses
    /// it at selection with `ModelNotFound` otherwise), and v0.16's `local-chat` walk sent any
    /// model id to the same adapter. With no adapter registered the turn still fails, but
    /// for want of an adapter, never because the model is unknown.
    #[tokio::test]
    async fn a_chat_turn_on_a_non_baseline_local_model_gets_past_selection() {
        let gw = Gateway::new(
            crate::gateway::baseline_local_config(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        let err = super::local_chat_turn(&gw, hello(), "llama3.2:3b".into(), None, Some(8))
            .await
            .expect_err("no adapter is registered, so the turn cannot be served");
        assert!(
            matches!(err, GatewayError::AllAttemptsFailed { .. }),
            "the turn failed before reaching the adapter: {err:?}"
        );
    }

    #[tokio::test]
    #[ignore] // loads gemma2:2b — slow; run explicitly: cargo test -p app -- --ignored infer_smoke
    async fn infer_smoke() {
        let gw = crate::gateway::build_gateway().await;
        let req = super::local_chat_request(hello(), "gemma2:2b".into(), None, Some(64));

        let res = gw.execute(&req).await.expect("infer ok");
        assert!(
            res.content
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false),
            "expected non-empty content from local inference, got: {:?}",
            res.content
        );
    }
}

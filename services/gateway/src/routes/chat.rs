use std::sync::Arc;
use std::time::Instant;

use axum::{
    body::Body,
    extract::State,
    http::{header, StatusCode},
    response::Response,
    Extension, Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use gateway::{
    store::{CallStatus, GatewayStore, InferenceCall, StoredTrace},
    types::{
        capability::Capability,
        request::{
            InferenceRequest, InferenceResponse, Message, MessageContent, MessageRole, Payload,
            ToolDefinition,
        },
        trace::{ExecutionTrace, TraceStatus},
    },
};

use tools::{
    run_tool_loop, AllowListResolver, InvokeCtx, ModelTurn, ToolDef, ToolInvocation, ToolInvoker,
    ToolLoopConfig, ToolResultMessage, TurnOutput,
};

use crate::{
    auth::Claims,
    routes::mcp::{resolve_ctx, GatewayAudit, GatewayRedactor, GatewayTransport},
    state::SharedState,
    store::PgGatewayStore,
};

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct ChatRequest {
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub chain: Option<String>,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// X1 (P11): the space whose (role×space) tool allow-list applies. Optional — with no space
    /// only role-wide grants resolve.
    #[serde(default)]
    pub space_id: Option<Uuid>,
    /// X1: `"auto"` enables the MCP agentic tool loop (offering only allow-listed tools); any
    /// other value / absent = no tools (the existing single-shot path, unchanged).
    #[serde(default)]
    pub tools: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ChatResponse {
    pub content: String,
    pub model: Option<String>,
    pub cost_usd: f64,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    /// X1: per-tool provenance for an agentic answer (`governance.tools[]`) — server/tool/
    /// outcome/redaction type+count/plane/latency, never raw args/output. Empty for plain chat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<tools::ToolProvenance>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn map_role(role: &str) -> MessageRole {
    match role {
        "assistant" => MessageRole::Assistant,
        "system" => MessageRole::System,
        "tool" => MessageRole::Tool,
        _ => MessageRole::User,
    }
}

/// Rough INPUT-token estimate for the worst-case pre-call reserve (~4 chars/token, a
/// standard heuristic) over every message plus the system prompt. Only needs to be a
/// sane upper-bound input to `budgets::estimate` so a large prompt paired with a tiny
/// `max_tokens` still reserves proportionally — over-reserve is released at commit.
fn estimate_input_tokens(req: &ChatRequest) -> u32 {
    let chars: usize = req
        .messages
        .iter()
        .map(|m| m.content.chars().count())
        .sum::<usize>()
        + req
            .system
            .as_deref()
            .map(|s| s.chars().count())
            .unwrap_or(0);
    (chars / 4).min(u32::MAX as usize) as u32
}

/// Refuse a request the engine would refuse for its addressing, before anything is spent.
///
/// gateway v0.17.0 refuses `chain` + `model` without a `router` (a chain selects its own
/// model, so the model beside it could never be the one priced and billed). `/v1/chat`
/// never sets a `router`, so naming both is always refused — as the caller's 400, not as the
/// 502 an engine refusal after the budget reserve would become.
fn check_addressing(req: &ChatRequest) -> Result<(), (StatusCode, String)> {
    if req.chain.is_some() && req.model.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "send either `chain` or `model`, not both: a chain selects its own model".to_string(),
        ));
    }
    Ok(())
}

/// Builds the engine request and returns the total number of redactions applied
/// across the messages + system prompt (a C6 governance signal). `mask` is the
/// workspace's DLP posture (Settings → "PII & tenant masking"); when off, content
/// passes through unredacted and the redaction count is 0.
fn build_inference_request(
    req: &ChatRequest,
    mask: bool,
    allow_fallback: bool,
) -> (InferenceRequest, u32) {
    // C4 §2 W5 — redact-in-flight: strip secrets/PII from every message and the
    // system prompt BEFORE they egress to any model (cloud especially). One-way
    // placeholders (v1). Redaction counts flow into the governance/quality signal.
    let redactor = crate::redact::Redactor;
    let mut redactions: u32 = 0;
    let mut clean_of = |s: &str| -> String {
        if !mask {
            return s.to_string();
        }
        let (clean, hits) = redactor.redact(s);
        redactions += hits.len() as u32;
        clean
    };
    let messages: Vec<Message> = req
        .messages
        .iter()
        .map(|m| Message::text(map_role(&m.role), clean_of(&m.content)))
        .collect();
    let system = req.system.as_ref().map(|s| clean_of(s));

    let ireq = InferenceRequest {
        capability: Capability::TextChat,
        model: req.model.clone(),
        router: None,
        chain: req.chain.clone(),
        payload: Payload::Chat {
            messages,
            system,
            max_tokens: req.max_tokens.or(Some(1024)),
            temperature: None,
            tools: Vec::new(),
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
        // MIG-2 (v0.4.6): AUTH context + panel/consensus addressing. None ⇒ no
        // crate-side quota (budgets enforced by C3), no panel/consensus fan-out.
        auth: None,
        panel: None,
        consensus: None,
        // Governance: when the workspace disabled "Automatic fallback", the engine
        // attempts only the primary model and surfaces its error instead of
        // silently stepping down the chain.
        allow_fallback,
        // F3-4 sets per-tenant BYOK credentials here from the vault key cache.
        credentials: Default::default(),
        // SP-ROUTE-1: per-request routing preferences are not yet surfaced on /v1/chat.
        // None ⇒ the default strategy, byte-identical to pre-slice behaviour.
        routing: None,
        correlation_id: None,
        timeout_ms: None,
        // gateway v0.17.0: no ledger session/project, and a candidate without a
        // `credentials` entry is served on the router's own key (the pre-v0.17 policy).
        session_id: None,
        project_id: None,
        credential_policy: Default::default(),
    };
    (ireq, redactions)
}

/// C3 hot-path preamble: resolve the caller's budget node and hard-reserve a
/// worst-case estimate BEFORE inference. **Fail-closed** — a token with no tenant,
/// a caller with no resolvable node, or an over-cap `hard` node is denied (402).
/// Returns `(tenant, node, hold)`; the hold is committed or released at the end of the call.
pub(crate) async fn reserve_budget(
    state: &SharedState,
    claims: &Claims,
    input_est: u32,
    max_tokens: u32,
) -> Result<(Uuid, Uuid, crate::budgets::Hold), (StatusCode, String)> {
    let tenant = claims.tenant_id.ok_or((
        StatusCode::PAYMENT_REQUIRED,
        "budgeted access required: token carries no tenant".to_string(),
    ))?;
    let subject = Uuid::parse_str(&claims.sub).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "invalid subject in token".to_string(),
        )
    })?;

    let node = crate::budgets::resolve_node(&state.pool, tenant, subject)
        .await
        .map_err(|e| match e {
            crate::budgets::BudgetError::NoNode => (
                StatusCode::PAYMENT_REQUIRED,
                "no budget node for caller — access denied".to_string(),
            ),
            // Don't leak raw sqlx/Postgres text (table/constraint names) to the client.
            crate::budgets::BudgetError::Db(err) => {
                tracing::error!(?err, "chat: budget node resolution db error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "budget service error".to_string(),
                )
            }
            crate::budgets::BudgetError::Exceeded => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "budget error".to_string(),
            ),
        })?;

    let est = crate::budgets::estimate(input_est, max_tokens);
    // request-level idempotency (response caching) is deferred; per-request reserve
    // guarantees no shared-hold bypass (each /v1/chat gets its own cap-gated hold).
    let hold = crate::budgets::reserve(&state.pool, tenant, node, est, None)
        .await
        .map_err(|e| match e {
            crate::budgets::BudgetError::Exceeded => (
                StatusCode::PAYMENT_REQUIRED,
                // structured so a client can POST /rpc/budgets/request with the node.
                serde_json::json!({
                    "error": "budget exceeded — hard cap reached",
                    "code": "budget_exceeded",
                    "budget_node_id": node
                })
                .to_string(),
            ),
            // Don't leak raw sqlx/Postgres text (table/constraint names) to the client.
            crate::budgets::BudgetError::Db(err) => {
                tracing::error!(?err, "chat: budget reserve db error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "budget service error".to_string(),
                )
            }
            crate::budgets::BudgetError::NoNode => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "budget error".to_string(),
            ),
        })?;

    Ok((tenant, node, hold))
}

/// Governance enforcement (§D Phase 3): model enablement is DERIVED from chain membership —
/// a model is usable iff it's in one of the tenant's active, key-configured CHAT chains
/// (catalog.chains_for_tenant). When a caller names a model explicitly, one that is in no viable
/// chat chain (never configured, or its router has no key) is refused (403) BEFORE reserving budget
/// or hitting a provider — a clean early block instead of a later no-key failure. This default-DENY
/// replaces the retired `tenant_model_state` toggle ('absent row = enabled' is gone); the admin
/// Models screen surfaces the same derived `enabled` read-only. Chain-routed calls (no explicit
/// model) are governed by per-step activation on the Routing screen, resolved inside the engine.
/// Fail-closed on a DB error (honest 500, not a misleading "disabled").
pub(crate) async fn ensure_model_enabled(
    state: &SharedState,
    claims: &Claims,
    model: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    let (Some(tenant), Some(model)) = (claims.tenant_id, model) else {
        return Ok(()); // no explicit model, or no tenant (reserve_budget will 402)
    };
    // §D Phase 3: enablement is DERIVED from chain membership (tenant_model_state retired). A
    // directly-requested model is allowed iff it is in one of the tenant's resolved+viable CHAT
    // chains — the same derivation as /v1/models/available, so the gate and the picker agree. A
    // model in no viable chat chain (never configured, or its router has no key) is a hard block.
    let enabled: bool = sqlx::query_scalar(
        "select exists( \
           select 1 from catalog.chains_for_tenant cft \
             join catalog.capability_types c on c.id = cft.capability_id \
            where cft.tenant_id = $1 and cft.model_full_name = $2 and c.name = 'chat')",
    )
    .bind(tenant)
    .bind(model)
    .fetch_one(&state.pool)
    .await
    .map_err(|e| {
        tracing::error!(?e, "chat: model-enablement check db error");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "governance service error".to_string(),
        )
    })?;
    if !enabled {
        return Err((
            StatusCode::FORBIDDEN,
            format!("model '{model}' is not enabled for this workspace"),
        ));
    }
    Ok(())
}

/// The workspace's DLP masking posture (Settings → "PII & tenant masking"). Default ON
/// (absent setting = masked); an admin can disable it as a capability-gated, audited
/// workspace policy. Fail-safe: a DB read error keeps masking ON.
pub(crate) async fn masking_enabled(state: &SharedState, tenant: Option<Uuid>) -> bool {
    let Some(tenant) = tenant else { return true };
    // §D Phase 4: reads the workspace toggle via the settings_for_tenant shield (governance.settings
    // absorbed tenant_settings). Fail-safe preserved: absent row → masking ON, DB error → ON.
    sqlx::query_scalar::<_, bool>(
        "select coalesce((select enabled from governance.settings_for_tenant \
           where tenant_id = $1 and setting_key = 'masking'), true)",
    )
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(true)
}

/// The workspace's "Automatic fallback" posture (Settings → step down on budget or
/// provider error without asking). Default ON (absent setting = enabled); an admin can
/// disable it as a capability-gated, audited workspace policy, pinning inference to the
/// primary model. Fail-safe: a DB read error keeps fallback ON (preserves availability).
pub(crate) async fn auto_fallback_enabled(state: &SharedState, tenant: Option<Uuid>) -> bool {
    let Some(tenant) = tenant else { return true };
    // §D Phase 4: workspace toggle via the settings_for_tenant shield. Fail-safe: absent/DB error → ON.
    sqlx::query_scalar::<_, bool>(
        "select coalesce((select enabled from governance.settings_for_tenant \
           where tenant_id = $1 and setting_key = 'autoFallback'), true)",
    )
    .bind(tenant)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(true)
}

/// F3 BYOK: overlay the caller-tenant's decrypted vault keys onto the request as the
/// per-call `credentials` override (the engine presents them for their routers), then restrict
/// the request to the routers the tenant can be served on ([`crate::keys::TenantRouterPolicy`]):
/// those it has a credential for, keyless ones, and ones the operator allowance covers. No
/// tenant, an empty map, a vault error, or tenant credentials disabled leaves the request with
/// no tenant credentials, so a key-requiring router outside the allowance is never selected —
/// the call is refused ([`engine_error`]) rather than run on the operator's key.
pub(crate) async fn inject_tenant_credentials(
    state: &SharedState,
    tenant: Option<Uuid>,
    ireq: &mut InferenceRequest,
) -> TenantCredentials {
    let lookup = match tenant {
        Some(tenant) => overlay_tenant_credentials(state, tenant, ireq).await,
        None => CredentialLookup::Resolved,
    };
    TenantCredentials {
        excluded: state.router_policy.restrict(ireq),
        allowance_exhausted: false,
        lookup,
    }
}

/// Run a tenant's call ([`execute_within_allowance`]) and record a call refused for want of a
/// usable provider in the tenant's audit log (`inference.refused`, with the [`refusal_code`]
/// as `data.code`). Every user-facing tenant call path (`/v1/chat`, its stream and tool turns,
/// `/v1/ask`) runs through here, after [`inject_tenant_credentials`].
pub(crate) async fn execute_tenant_call(
    state: &SharedState,
    claims: &Claims,
    tenant: Uuid,
    ireq: &mut InferenceRequest,
    creds: &mut TenantCredentials,
    estimate: f64,
) -> Result<InferenceResponse, gateway::types::error::GatewayError> {
    let result = execute_within_allowance(state, tenant, ireq, creds, estimate).await;
    if let Some(code) = result.as_ref().err().and_then(|e| refusal_code(e, creds)) {
        crate::routes::rpc::audit_data(
            state,
            tenant,
            Uuid::parse_str(&claims.sub).ok(),
            "inference.refused",
            "tenant",
            Some(tenant),
            serde_json::json!({ "code": code }),
        )
        .await;
    }
    result
}

/// Run a tenant's call on the engine, holding the operator's keys to the tenant's platform
/// allowance (DECISIONS §12 (c)). When the request could reach a router on an operator key, its
/// worst-case `estimate` is reserved against the allowance first; if the allowance cannot cover
/// it (or cannot be read), those routers are excluded and `creds` records why, so a refusal
/// names the remedy. The hold is settled with the cost the operator key actually served. Every
/// engine call made for a tenant runs through here — [`execute_tenant_call`] and the quality
/// judge (`crate::judge`) — after [`inject_tenant_credentials`].
pub(crate) async fn execute_within_allowance(
    state: &SharedState,
    tenant: Uuid,
    ireq: &mut InferenceRequest,
    creds: &mut TenantCredentials,
    estimate: f64,
) -> Result<InferenceResponse, gateway::types::error::GatewayError> {
    let operator_routers = state.router_policy.operator_routers(ireq);
    let mut hold = None;
    if !operator_routers.is_empty() {
        match crate::allowance::Hold::reserve(&state.pool, tenant, estimate).await {
            Ok(Some(reserved)) => hold = Some(reserved),
            Ok(None) => {
                crate::keys::TenantRouterPolicy::exclude(ireq, &operator_routers);
                creds.excluded = true;
                creds.allowance_exhausted = true;
            }
            Err(e) => {
                tracing::error!(
                    ?e,
                    "chat: platform allowance reserve failed; operator keys withheld"
                );
                crate::keys::TenantRouterPolicy::exclude(ireq, &operator_routers);
                creds.excluded = true;
            }
        }
    }
    let result = crate::keys::execute_for_tenant(&state.gateway, ireq).await;
    if let Some(hold) = hold {
        let spent = result
            .as_ref()
            .map(|resp| operator_spend(resp, &operator_routers, hold.amount()))
            .unwrap_or(0.0);
        if let Err(e) = hold.settle(spent).await {
            tracing::error!(?e, "chat: platform allowance settle failed");
        }
    }
    result
}

/// The cost of `resp` when an operator key served it: its serving attempt ran on the operator's
/// credential on one of `operator_routers`. 0 otherwise. When the cost of an operator-served
/// call is unknown (an unpriced model, or an adapter that reported no usage) it is charged the
/// `reserved` hold, never nothing.
fn operator_spend(resp: &InferenceResponse, operator_routers: &[String], reserved: f64) -> f64 {
    let served_on_operator_key = resp.attempts.last().is_some_and(|a| {
        a.credential_source == Some(gateway::types::credential::CredentialSource::Operator)
            && operator_routers.contains(&a.adapter)
    });
    if !served_on_operator_key {
        return 0.0;
    }
    resp.actual_cost
        .as_ref()
        .map(|c| c.total_cost)
        .unwrap_or(reserved)
}

/// What resolving a tenant's credentials found for one request — the context [`engine_error`]
/// needs to answer an engine failure with the right remedy.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TenantCredentials {
    /// Whether the operator-key policy excluded any router from the request.
    pub excluded: bool,
    /// Whether routers were excluded because the tenant's platform allowance could not cover
    /// the call on an operator key ([`execute_tenant_call`]).
    pub allowance_exhausted: bool,
    /// Whether the tenant's own credentials could be read.
    pub lookup: CredentialLookup,
}

/// The outcome of reading a tenant's own credentials from the vault.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CredentialLookup {
    /// Read (possibly none stored).
    #[default]
    Resolved,
    /// The vault failed to read or decrypt them.
    StoreError,
    /// Tenant credentials are disabled on this instance (no KEK).
    Disabled,
}

/// The vault half of [`inject_tenant_credentials`]: the tenant's api_key and OAuth credentials,
/// keyed by router name. Reports whether they could be read.
async fn overlay_tenant_credentials(
    state: &SharedState,
    tenant: Uuid,
    ireq: &mut InferenceRequest,
) -> CredentialLookup {
    if !state.byok_enabled {
        return CredentialLookup::Disabled;
    }
    let mut lookup = CredentialLookup::Resolved;
    let mut none_stored = true;
    // api_key credentials (raw values → the engine's x-api-key path).
    match state.tenant_keys.get(tenant).await {
        Ok(creds) if !creds.is_empty() => {
            ireq.credentials = (*creds).clone();
            none_stored = false;
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!("F3: tenant key resolve failed, no tenant credentials: {e}");
            lookup = CredentialLookup::StoreError;
        }
    }
    // OAuth credentials — marked with the kernel `oauth:` prefix so the adapter presents them
    // as a bearer token. Overlaid on the same map keyed by router name; a router with both an
    // api_key and an oauth credential gets the oauth one (the adapter honours the marker).
    match state.tenant_keys.get_oauth(tenant).await {
        Ok(oauth) => {
            none_stored &= oauth.is_empty();
            for (router, token) in oauth.iter() {
                ireq.credentials.insert(
                    router.clone(),
                    format!("{}{}", gateway::types::credential::OAUTH_PREFIX, token),
                );
            }
        }
        Err(e) => {
            tracing::warn!("F3: tenant oauth resolve failed, no oauth credentials: {e}");
            lookup = CredentialLookup::StoreError;
        }
    }
    // The cache is per instance and is invalidated only where a credential is written. Don't
    // keep "none stored": the tenant's first provider, connected through another instance, is
    // then used here on the next call.
    if none_stored && lookup == CredentialLookup::Resolved {
        state.tenant_keys.invalidate(tenant).await;
    }
    lookup
}

/// Snapshot the engine's routing decision as an `ExecutionTrace` for the ledger, linked to
/// the ledger row `call_id`. The engine returns the ordered `attempts` chain on the response
/// — each hop's adapter/model/status/duration plus the error that forced a fallback — which
/// is exactly the "why this model" story Activity/Requests replay per call. The engine's
/// internal candidate/skipped lists are not surfaced on the response, so those stay empty.
pub(crate) fn build_trace(
    call_id: Uuid,
    capability: Capability,
    resp: &InferenceResponse,
    duration_ms: u64,
    recorded_at: chrono::DateTime<Utc>,
) -> StoredTrace {
    let trace = ExecutionTrace {
        request_id: call_id.to_string(),
        capability,
        status: if resp.success {
            TraceStatus::Success
        } else {
            TraceStatus::Failed
        },
        duration_ms,
        candidates: Vec::new(),
        skipped: Vec::new(),
        attempts: resp.attempts.clone(),
        estimated_cost: resp.estimated_cost.clone(),
        actual_cost: resp.actual_cost.clone(),
        // SP-ROUTE-1: PROPAGATE, don't default. The engine's ordering explanation rides on
        // the response, and this trace is what `GET /v1/requests/{id}/trace` serves — the
        // "why this model" answer. Defaulting to None here would compile and silently drop
        // it, leaving the trace looking complete while the explanation is gone.
        // gateway v0.17.0 boxes the decision on the response; the trace keeps it unboxed.
        routing: resp.routing.as_deref().cloned(),
        created_at: recorded_at,
        // gh#37: where the call was served — the successful attempt's recorded location.
        location: torii_core::metering::served_location(&resp.attempts),
    };
    StoredTrace {
        id: Uuid::new_v4(),
        inference_call_id: Some(call_id),
        trace,
        created_at: recorded_at,
    }
}

/// A JSON error `Response` (used by the streaming handler, which can't `?`-return a tuple).
fn error_response(code: StatusCode, msg: &str) -> Response {
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::json!({ "error": msg }).to_string()))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::empty())
                .unwrap()
        })
}

/// What a served call is charged, given `held` — the worst case reserved for it.
///
/// A call served on the local plane costs nothing. Otherwise the engine's cost basis decides:
/// a priced call is charged what it cost, a call that failed before anything could be billed
/// nothing, and a call whose cost is unknown — no pricing, no reported usage, or a billing
/// outcome the engine cannot know — is charged the larger of the reserved worst case and the
/// engine's own presumption, never $0. A response without an attribution (one the engine did
/// not build) is charged its reported cost, else the reserved worst case.
pub(crate) fn metered_cost(resp: &InferenceResponse, held: f64) -> f64 {
    use gateway::types::cost::CostBasis;
    if torii_core::metering::served_plane(&resp.attempts) == "local" {
        return 0.0;
    }
    let Some(a) = resp.attribution.as_deref() else {
        return resp.actual_cost.as_ref().map_or(held, |c| c.total_cost);
    };
    let presumed = a.charged_usd_micros as f64 / 1_000_000.0;
    match a.cost_basis {
        CostBasis::Priced => a.cost.as_ref().map_or(presumed, |c| c.total_cost),
        CostBasis::Unbilled => 0.0,
        CostBasis::Unpriced | CostBasis::Unmetered | CostBasis::Presumed => held.max(presumed),
    }
}

/// The refusal for a budgeted call the engine would not start because a candidate it could
/// take has no pricing: a cost that cannot be known cannot be held against a budget. The
/// engine skips such a candidate before dispatch when the request carries a budget (its hold);
/// a priced candidate on the same chain still serves. `None` for every other engine error.
pub(crate) fn unpriced_refusal(
    err: &gateway::types::error::GatewayError,
) -> Option<(StatusCode, String)> {
    let skipped = match err {
        gateway::types::error::GatewayError::AllGated { skipped, .. }
        | gateway::types::error::GatewayError::NoCandidates { skipped, .. } => skipped,
        _ => return None,
    };
    skipped
        .iter()
        .any(|s| s.contains("model has no pricing"))
        .then(|| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({
                    "error": "model has no pricing: its cost cannot be charged against a budget",
                    "code": "model_unpriced",
                })
                .to_string(),
            )
        })
}

/// The client-facing answer for an engine failure. A tenant with no credential for any router
/// that could serve the request gets a typed 403 `provider_not_connected` naming the remedy
/// (DECISIONS §12 (c)) — unless its own credentials could not be read, which is a typed 503
/// `credential_service_unavailable` (connecting a provider would not help); anything else is a
/// 502 that discloses no upstream/provider internals (the caller logs the error server-side).
/// A tenant whose platform allowance could not cover the call on the operator's key gets a typed
/// 403 `platform_allowance_exhausted` with the same remedy.
pub(crate) fn engine_error(
    e: &gateway::types::error::GatewayError,
    creds: &TenantCredentials,
) -> (StatusCode, String) {
    let (status, error) = match refusal_code(e, creds) {
        Some(code @ "credential_service_unavailable") => (
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({
                "error": "Your workspace's provider credentials can't be used right now. \
                          Retry shortly; if this persists, contact your administrator.",
                "code": code,
            }),
        ),
        Some(code @ "platform_allowance_exhausted") => (
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "This workspace's platform allowance is used up. Connect a provider \
                          (your own API key) in Connections, then retry.",
                "code": code,
            }),
        ),
        Some(code) => (
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "No provider is connected for this workspace. Connect a provider \
                          (your own API key) in Connections, then retry.",
                "code": code,
            }),
        ),
        None => {
            return (
                StatusCode::BAD_GATEWAY,
                "upstream provider error".to_string(),
            )
        }
    };
    (status, error.to_string())
}

/// Why an engine failure is the tenant's to resolve rather than a provider outage, as the typed
/// code [`engine_error`] answers with — `None` for anything else. Credentials that could not be
/// read come first (connecting a provider would not help), then a spent platform allowance,
/// then no provider connected.
fn refusal_code(
    e: &gateway::types::error::GatewayError,
    creds: &TenantCredentials,
) -> Option<&'static str> {
    if !crate::keys::is_provider_not_connected(e, creds.excluded) {
        return None;
    }
    Some(if creds.lookup != CredentialLookup::Resolved {
        "credential_service_unavailable"
    } else if creds.allowance_exhausted {
        "platform_allowance_exhausted"
    } else {
        "provider_not_connected"
    })
}

// ---------------------------------------------------------------------------
// POST /v1/chat
// ---------------------------------------------------------------------------

pub async fn post_chat(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(req): Json<ChatRequest>,
) -> Result<Json<ChatResponse>, (StatusCode, String)> {
    // X1 (P11): opt-in MCP agentic tool loop. Gated on `tools == "auto"` so every existing caller
    // (no `tools` field) takes the unchanged single-shot path below — no regression.
    if req.tools.as_deref() == Some("auto") {
        return post_chat_with_tools(&claims, &state, &req).await;
    }
    check_addressing(&req)?;
    let mask = masking_enabled(&state, claims.tenant_id).await;
    let allow_fallback = auto_fallback_enabled(&state, claims.tenant_id).await;
    let (mut ireq, redactions) = build_inference_request(&req, mask, allow_fallback);
    let creds = inject_tenant_credentials(&state, claims.tenant_id, &mut ireq).await;
    let max_tokens = req.max_tokens.unwrap_or(1024);
    let input_est = estimate_input_tokens(&req);

    // Governance: refuse a workspace-disabled named model before spending anything.
    ensure_model_enabled(&state, &claims, req.model.as_deref()).await?;

    // C3: resolve the caller's budget node + hard reserve BEFORE inference (fail-closed).
    // request-level idempotency (response caching) is deferred; every request performs
    // its own independent cap-gated reserve → no shared-hold budget bypass.
    let (tenant, node, hold) = reserve_budget(&state, &claims, input_est, max_tokens).await?;
    // The engine admits only a candidate whose priced worst case fits the hold, and none
    // without pricing (unknown, never free) — unless an operator key could serve this
    // call: then the platform-allowance hold bounds the spend instead, and an unpriced
    // operator-served call is charged its hold. Never $0 either way.
    if state.router_policy.operator_routers(&ireq).is_empty() {
        ireq.budget = Some(hold.amount());
    }

    // C3: the call runs with its hold — the actual spend is committed (the surplus released), or
    // the hold released if inference failed — and completes even if this request goes away.
    let start = Instant::now();
    let estimate = crate::budgets::estimate(input_est, max_tokens);
    let held = hold.amount();
    let creds = Arc::new(tokio::sync::Mutex::new(creds));
    let exec = hold
        .run(
            {
                let state = state.clone();
                let claims = claims.clone();
                let creds = Arc::clone(&creds);
                async move {
                    let mut creds = creds.lock().await;
                    execute_tenant_call(&state, &claims, tenant, &mut ireq, &mut creds, estimate)
                        .await
                }
            },
            move |r| metered_cost(r, held),
        )
        .await;
    let duration_ms = start.elapsed().as_millis() as u64;

    let resp = match exec {
        Ok(r) => r,
        Err(e) => {
            if let Some(refusal) = unpriced_refusal(&e) {
                return Err(refusal);
            }
            // Don't disclose upstream/provider internals to the client — log server-side.
            tracing::error!("chat: gateway execute error: {}", e);
            return Err(engine_error(&e, &*creds.lock().await));
        }
    };

    // --- Map response ---
    // C4 governance: redact the model's OUTPUT before it reaches the client (a model
    // must not echo a secret back out) and count redactions for the governance signal.
    // Honors the same workspace masking posture as the input side.
    let (content, output_redactions) = {
        let raw = resp.content.clone().unwrap_or_default();
        if mask {
            let (clean, hits) = crate::redact::Redactor.redact(&raw);
            (clean, hits.len() as u32)
        } else {
            (raw, 0)
        }
    };
    let model = resp.model.clone();
    let cost_usd = metered_cost(&resp, held);
    let input_tokens = resp.usage.as_ref().map(|u| u.input_tokens);
    let output_tokens = resp.usage.as_ref().map(|u| u.output_tokens);

    let chat_response = ChatResponse {
        content,
        model: model.clone(),
        cost_usd,
        input_tokens,
        output_tokens,
        tools: Vec::new(),
    };

    // --- Persist (best-effort) — tenant is known (reserve_budget errored otherwise) ---
    let main_call_id = Uuid::new_v4(); // hoisted so the C6 judge can key its score to it
    {
        let successful_attempt = resp.attempts.last();
        let adapter = successful_attempt
            .map(|a| a.adapter.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let api_model_id = successful_attempt.map(|a| a.api_model_id.clone());

        let call = InferenceCall {
            id: main_call_id,
            session_id: None,
            project_id: None,
            subject_id: Some(node), // C3: metered against the resolved budget node
            tier: None,
            capability: Capability::TextChat,
            chain_id: req.chain.clone(),
            adapter,
            model: model.unwrap_or_default(),
            api_model_id,
            input_tokens,
            output_tokens,
            cost_usd,
            cost_estimated: resp.estimated_cost.as_ref().map(|e| e.estimated), // §D LN-4
            duration_ms,
            status: if resp.success {
                CallStatus::Success
            } else {
                CallStatus::Failed
            },
            error_type: None,
            fallback_sequence: resp.attempts.len() as u8,
            recorded_at: Utc::now(),
            run_id: None,
            // gateway v0.17.0: torii builds this ledger row itself, as before; credential
            // source, caller attribution and hold settlement are not carried yet; the cost basis is.
            credential_source: None,
            caller_id: None,
            cost_basis: resp.attribution.as_deref().map(|a| a.cost_basis),
            charged_usd_micros: None,
            reservations: Vec::new(),
        };

        let store = PgGatewayStore {
            pool: state.pool.clone(),
            tenant_id: tenant,
        };

        if let Err(e) = store.insert_inference_call(&call).await {
            tracing::warn!("chat: persist inference_call failed (best-effort): {}", e);
        } else {
            // Per-call routing trace (the "why this model" attempt chain) → execution_traces,
            // linked to this ledger row. Best-effort: a trace failure never affects the answer.
            let stored_trace = build_trace(
                call.id,
                call.capability.clone(),
                &resp,
                duration_ms,
                call.recorded_at,
            );
            if let Err(e) = store.insert_execution_trace(&stored_trace).await {
                tracing::warn!("chat: persist execution_trace failed (best-effort): {}", e);
            }
            // C6: one implicit quality-signal batch per call, keyed to the ledger row.
            let exec_loc = torii_core::metering::served_plane(&stored_trace.trace.attempts);
            crate::quality::record_call_signals(
                &state.pool,
                tenant,
                &crate::quality::CallSignals {
                    inference_call_id: call.id,
                    actor_id: Some(node),
                    latency_ms: duration_ms,
                    cost_usd,
                    input_tokens,
                    output_tokens,
                    redactions,
                    execution_location: exec_loc.to_string(),
                    success: resp.success,
                },
            )
            .await;

            // C4: governance signal — redaction counts, prompt-injection flag, and the
            // "why-this-model" routing trace (advisory in v1; classification defaults to
            // 'internal' until C5/RAG supplies per-space/citation classification).
            let injection = req
                .messages
                .iter()
                .any(|m| crate::governance::scan_injection(&m.content));
            let why = crate::governance::why_model(
                &call.model,
                &call.adapter,
                resp.attempts.len(),
                req.chain.as_deref(),
            );
            let gov = serde_json::json!({
                "input_redactions": redactions,
                "output_redactions": output_redactions,
                "injection_suspected": injection,
                "why_model": why,
                "classification": "internal",
            });
            let _ = sqlx::query(
                "insert into metering.quality_signals \
                   (tenant_id, id, subject_type, inference_call_id, signal_key, signal_class, \
                    value_json, source, actor_id, schema_version) \
                 values ($1, gen_random_uuid(), 'call', $2, 'governance', 'implicit', \
                         $3::jsonb, 'gateway', $4, 1)",
            )
            .bind(tenant)
            .bind(call.id)
            .bind(gov.to_string())
            .bind(node)
            .execute(&state.pool)
            .await;
        }
    }

    // C6: opt-in LLM-as-judge — score the response on the local `judge` chain (gemma4,
    // $0), spawned so it never adds latency to this response. Default-off per tenant.
    if crate::judge::judge_enabled(&state, tenant).await {
        let question = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let answer = chat_response.content.clone();
        tokio::spawn(crate::judge::judge_response(
            state.clone(),
            tenant,
            node,
            main_call_id,
            question,
            answer,
        ));
    }

    Ok(Json(chat_response))
}

// ---------------------------------------------------------------------------
// POST /v1/chat/stream  (SSE, best-effort)
// ---------------------------------------------------------------------------

/// SSE data line: `data: <json>\n\n`
fn sse_data(payload: &serde_json::Value) -> Vec<u8> {
    format!("data: {}\n\n", payload).into_bytes()
}

/// SSE error event followed by a done sentinel so the client can close.
fn sse_error(msg: &str) -> Vec<u8> {
    let v = serde_json::json!({ "error": msg });
    format!("event: error\ndata: {}\n\n", v).into_bytes()
}

pub async fn post_chat_stream(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(req): Json<ChatRequest>,
) -> Response {
    if let Err((code, msg)) = check_addressing(&req) {
        return error_response(code, &msg);
    }
    let mask = masking_enabled(&state, claims.tenant_id).await;
    let allow_fallback = auto_fallback_enabled(&state, claims.tenant_id).await;
    let (mut ireq, redactions) = build_inference_request(&req, mask, allow_fallback);
    let mut creds = inject_tenant_credentials(&state, claims.tenant_id, &mut ireq).await;
    let max_tokens = req.max_tokens.unwrap_or(1024);
    let input_est = estimate_input_tokens(&req);

    // Governance: refuse a workspace-disabled named model before opening the stream.
    if let Err((code, msg)) = ensure_model_enabled(&state, &claims, req.model.as_deref()).await {
        return error_response(code, &msg);
    }

    // C3: resolve budget node + hard reserve BEFORE streaming (fail-closed). A denied
    // caller gets a synchronous JSON error — the stream is never opened (no bypass).
    // request-level idempotency (response caching) is deferred; every request performs
    // its own independent cap-gated reserve → no shared-hold budget bypass.
    let (tenant, node, hold) = match reserve_budget(&state, &claims, input_est, max_tokens).await {
        Ok(v) => v,
        Err((code, msg)) => return error_response(code, &msg),
    };
    // As in post_chat: budget-gate unless an operator key could serve (see there).
    if state.router_policy.operator_routers(&ireq).is_empty() {
        ireq.budget = Some(hold.amount());
    }

    // Channel that carries SSE-formatted lines as raw bytes.
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::convert::Infallible>>(32);

    tokio::spawn(async move {
        let start = Instant::now();
        let estimate = crate::budgets::estimate(input_est, max_tokens);
        match execute_tenant_call(&state, &claims, tenant, &mut ireq, &mut creds, estimate).await {
            Ok(resp) => {
                // C4 governance: redact the model's OUTPUT before it streams to the client
                // (parity with post_chat), honoring the workspace masking posture.
                let raw = resp.content.clone().unwrap_or_default();
                let out = if mask {
                    crate::redact::Redactor.redact(&raw).0
                } else {
                    raw
                };
                let chunk = serde_json::json!({
                    "content": out,
                    "model": resp.model.clone(),
                    "done": false,
                });
                let _ = tx.send(Ok(sse_data(&chunk))).await;

                let cost_usd = metered_cost(&resp, hold.amount());

                // Emit done event with metadata
                let done_chunk = serde_json::json!({
                    "done": true,
                    "model": resp.model.clone(),
                    "cost_usd": cost_usd,
                    "input_tokens": resp.usage.as_ref().map(|u| u.input_tokens),
                    "output_tokens": resp.usage.as_ref().map(|u| u.output_tokens),
                });
                let _ = tx.send(Ok(sse_data(&done_chunk))).await;

                // C3: commit the actual spend against the reserved hold.
                if let Err(e) = hold.commit(cost_usd).await {
                    tracing::warn!("chat/stream: budget commit failed: {}", e);
                }

                // Best-effort persist (mirror of post_chat) — tenant known via reserve.
                {
                    let duration_ms = start.elapsed().as_millis() as u64;
                    // Hoist the id/timestamp so the ledger row + its routing trace share them,
                    // and snapshot the trace while `resp` is still fully intact (before its
                    // `model` field is moved into the call below).
                    let call_id = Uuid::new_v4();
                    let recorded_at = Utc::now();
                    let stored_trace = build_trace(
                        call_id,
                        Capability::TextChat,
                        &resp,
                        duration_ms,
                        recorded_at,
                    );
                    let successful_attempt = resp.attempts.last();
                    let adapter = successful_attempt
                        .map(|a| a.adapter.clone())
                        .unwrap_or_else(|| "unknown".to_string());
                    let api_model_id = successful_attempt.map(|a| a.api_model_id.clone());

                    let call = InferenceCall {
                        id: call_id,
                        session_id: None,
                        project_id: None,
                        subject_id: Some(node), // C3: metered against the resolved budget node
                        tier: None,
                        capability: Capability::TextChat,
                        chain_id: req.chain.clone(),
                        adapter,
                        model: resp.model.unwrap_or_default(),
                        api_model_id,
                        input_tokens: resp.usage.as_ref().map(|u| u.input_tokens),
                        output_tokens: resp.usage.as_ref().map(|u| u.output_tokens),
                        cost_usd,
                        cost_estimated: resp.estimated_cost.as_ref().map(|e| e.estimated), // §D LN-4
                        duration_ms,
                        status: CallStatus::Success,
                        error_type: None,
                        fallback_sequence: resp.attempts.len() as u8,
                        recorded_at,
                        run_id: None,
                        // gateway v0.17.0: torii builds this ledger row itself, as before; credential
                        // source, caller attribution and hold settlement are not carried yet; the cost basis is.
                        credential_source: None,
                        caller_id: None,
                        cost_basis: resp.attribution.as_deref().map(|a| a.cost_basis),
                        charged_usd_micros: None,
                        reservations: Vec::new(),
                    };

                    let store = PgGatewayStore {
                        pool: state.pool.clone(),
                        tenant_id: tenant,
                    };
                    if let Err(e) = store.insert_inference_call(&call).await {
                        tracing::warn!("chat/stream: persist failed (best-effort): {}", e);
                    } else {
                        // Per-call routing trace → execution_traces (best-effort), like post_chat.
                        if let Err(e) = store.insert_execution_trace(&stored_trace).await {
                            tracing::warn!(
                                "chat/stream: persist execution_trace failed (best-effort): {}",
                                e
                            );
                        }
                        // C6: one implicit quality-signal batch per call, keyed to the ledger row.
                        let exec_loc =
                            torii_core::metering::served_plane(&stored_trace.trace.attempts);
                        crate::quality::record_call_signals(
                            &state.pool,
                            tenant,
                            &crate::quality::CallSignals {
                                inference_call_id: call.id,
                                actor_id: Some(node),
                                latency_ms: duration_ms,
                                cost_usd,
                                input_tokens: call.input_tokens,
                                output_tokens: call.output_tokens,
                                redactions,
                                execution_location: exec_loc.to_string(),
                                success: true,
                            },
                        )
                        .await;
                    }
                }
            }
            Err(e) => {
                // inference failed — release the hold (no spend).
                hold.release().await;
                if unpriced_refusal(&e).is_some() {
                    let _ = tx.send(Ok(sse_error("model has no pricing"))).await;
                    return;
                }
                // Don't disclose upstream/provider internals to the client — log server-side.
                tracing::error!("chat/stream: gateway execute error: {}", e);
                // A typed refusal is already a JSON object; an outage message gets wrapped.
                let (code, body) = engine_error(&e, &creds);
                let event = if code != StatusCode::BAD_GATEWAY {
                    format!("event: error\ndata: {body}\n\n").into_bytes()
                } else {
                    sse_error(&body)
                };
                let _ = tx.send(Ok(event)).await;
            }
        }
    });

    let stream = ReceiverStream::new(rx);

    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("Connection", "keep-alive")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::empty())
                .unwrap()
        })
}

// ---------------------------------------------------------------------------
// X1 (P11) · agentic MCP tool loop over /v1/chat
// ---------------------------------------------------------------------------

/// The tools-enabled path: resolve the caller's default-deny `(role×space)` allow-list, then run
/// the bounded agentic loop (offering ONLY allowed tools; every tool call enforced + redacted by
/// the runtime). Budget is metered per model turn (reserve→commit each turn). Returns the answer
/// plus `governance.tools[]` provenance. On any resolver error we offer NO tools (fail-safe)
/// rather than opening the surface.
async fn post_chat_with_tools(
    claims: &Claims,
    state: &SharedState,
    req: &ChatRequest,
) -> Result<Json<ChatResponse>, (StatusCode, String)> {
    let tenant = claims.tenant_id.ok_or((
        StatusCode::PAYMENT_REQUIRED,
        "budgeted access required: token carries no tenant".to_string(),
    ))?;
    let rctx = resolve_ctx(claims).ok_or((
        StatusCode::FORBIDDEN,
        "no tenant/roles resolved for tool use".to_string(),
    ))?;

    // O3-2 governance: a policy can disable the whole tools feature (a locked/off kill-switch)
    // regardless of grants. Ungoverned (no policy) → the allow-list is the gate.
    let tools_gov = crate::routes::config::resolve_feature(
        &state.pool,
        tenant,
        &claims.role_ids,
        "tools",
        req.space_id,
    )
    .await;
    let allowed = if tools_gov.governed && !tools_gov.enabled {
        tracing::info!(
            "chat/tools: tools feature disabled by governance ({}) — offering no tools",
            tools_gov.source
        );
        Default::default()
    } else {
        // Default-deny: a resolver error offers NO tools (never widen the surface on failure).
        AllowListResolver::new(&state.pool)
            .resolve(&rctx, req.space_id)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("chat/tools: allow-list resolve failed, offering no tools: {e}");
                Default::default()
            })
    };

    let mask = masking_enabled(state, Some(tenant)).await;
    let allow_fallback = auto_fallback_enabled(state, Some(tenant)).await;

    // Redact the base prompt in-flight (parity with the single-shot path).
    let clean = |s: &str| -> String {
        if mask {
            crate::redact::Redactor.redact(s).0
        } else {
            s.to_string()
        }
    };
    let base: Vec<Message> = req
        .messages
        .iter()
        .map(|m| Message::text(map_role(&m.role), clean(&m.content)))
        .collect();
    let system = req.system.as_ref().map(|s| clean(s));

    let turn = GatewayModelTurn {
        state,
        claims,
        tenant,
        mask,
        allow_fallback,
        max_tokens: req.max_tokens.unwrap_or(1024),
        system,
        messages: std::sync::Mutex::new(base),
        total_cost: std::sync::Mutex::new(0.0),
        last_model: std::sync::Mutex::new(None),
        refusal: std::sync::Mutex::new(None),
    };
    let transport = GatewayTransport {
        pool: state.pool.clone(),
    };
    let redactor = GatewayRedactor { mask };
    let audit = GatewayAudit {
        pool: state.pool.clone(),
    };
    let invoker = ToolInvoker::new(&transport, &redactor, &audit);
    let ictx = InvokeCtx {
        tenant_id: tenant,
        actor_id: rctx.actor_id,
    };

    let result = run_tool_loop(&ToolLoopConfig::default(), &ictx, &allowed, &invoker, &turn)
        .await
        .map_err(|e| {
            tracing::error!("chat/tools: loop error: {e}");
            turn.refusal
                .lock()
                .unwrap()
                .take()
                .unwrap_or((StatusCode::BAD_GATEWAY, "tool loop error".to_string()))
        })?;

    let model = turn.last_model.lock().unwrap().clone();
    let cost_usd = *turn.total_cost.lock().unwrap();
    Ok(Json(ChatResponse {
        content: result.answer,
        model,
        cost_usd,
        input_tokens: None,
        output_tokens: None,
        tools: result.provenance,
    }))
}

/// One metered model turn for the agentic loop. Owns the growing engine transcript (interior
/// mutable) + the running cost/model, so the pure `crates/tools` driver stays engine-independent.
struct GatewayModelTurn<'a> {
    state: &'a SharedState,
    claims: &'a Claims,
    tenant: Uuid,
    mask: bool,
    allow_fallback: bool,
    max_tokens: u32,
    system: Option<String>,
    /// user/assistant/tool messages accumulated across turns (NOT the system prompt).
    messages: std::sync::Mutex<Vec<Message>>,
    total_cost: std::sync::Mutex<f64>,
    last_model: std::sync::Mutex<Option<String>>,
    /// A typed refusal from a turn ("connect a provider"), surfaced as the loop's answer instead
    /// of a generic tool-loop error.
    refusal: std::sync::Mutex<Option<(StatusCode, String)>>,
}

#[async_trait::async_trait]
impl ModelTurn for GatewayModelTurn<'_> {
    async fn turn(
        &self,
        tools_offered: &[ToolDef],
        results: &[ToolResultMessage],
    ) -> Result<TurnOutput, tools::ToolError> {
        // Append the prior round's tool results, then snapshot the transcript (lock never held
        // across an await).
        let snapshot = {
            let mut msgs = self.messages.lock().unwrap();
            for r in results {
                msgs.push(Message::tool_result(r.id.clone(), r.content.clone()));
            }
            msgs.clone()
        };

        // Offer ONLY the resolved allowed tools (default-deny at the offer point).
        let tool_defs: Vec<ToolDefinition> = tools_offered
            .iter()
            .map(|t| ToolDefinition {
                name: t.offered_name.clone(),
                description: t.description.clone(),
                input_schema: t.input_schema.clone(),
            })
            .collect();

        let input_est = (snapshot
            .iter()
            .map(|m| m.content.as_text().chars().count())
            .sum::<usize>()
            / 4)
        .min(u32::MAX as usize) as u32;

        let mut ireq = InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: Some("chat".to_string()),
            payload: Payload::Chat {
                messages: snapshot,
                system: self.system.clone(),
                max_tokens: Some(self.max_tokens),
                temperature: None,
                tools: tool_defs,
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
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: self.allow_fallback,
            credentials: Default::default(),
            // SP-ROUTE-1: agentic tool-loop turns inherit the chain's order.
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            // gateway v0.17.0: no ledger session/project, and a candidate without a
            // `credentials` entry is served on the router's own key (the pre-v0.17 policy).
            session_id: None,
            project_id: None,
            credential_policy: Default::default(),
        };
        let creds = inject_tenant_credentials(self.state, Some(self.tenant), &mut ireq).await;

        // Per-turn budget reserve (D6: one metered call per turn).
        let (_t, node, hold) = reserve_budget(self.state, self.claims, input_est, self.max_tokens)
            .await
            .map_err(|(code, msg)| tools::ToolError::Transport(format!("budget {code}: {msg}")))?;
        // Budget-gate unless an operator key could serve (allowance hold bounds instead).
        if self.state.router_policy.operator_routers(&ireq).is_empty() {
            ireq.budget = Some(hold.amount());
        }

        // The turn runs with its hold: committed or released even if the request goes away.
        let start = Instant::now();
        let estimate = crate::budgets::estimate(input_est, self.max_tokens);
        let held = hold.amount();
        let creds = Arc::new(tokio::sync::Mutex::new(creds));
        let exec = hold
            .run(
                {
                    let state = self.state.clone();
                    let claims = self.claims.clone();
                    let creds = Arc::clone(&creds);
                    let tenant = self.tenant;
                    async move {
                        let mut creds = creds.lock().await;
                        execute_tenant_call(
                            &state, &claims, tenant, &mut ireq, &mut creds, estimate,
                        )
                        .await
                    }
                },
                move |r| metered_cost(r, held),
            )
            .await;
        let duration_ms = start.elapsed().as_millis() as u64;
        let resp = match exec {
            Ok(r) => r,
            Err(e) => {
                let answer = engine_error(&e, &*creds.lock().await);
                if answer.0 != StatusCode::BAD_GATEWAY {
                    *self.refusal.lock().unwrap() = Some(answer);
                }
                return Err(tools::ToolError::Transport(format!("engine: {e}")));
            }
        };

        let cost = metered_cost(&resp, held);
        *self.total_cost.lock().unwrap() += cost;
        if let Some(m) = &resp.model {
            *self.last_model.lock().unwrap() = Some(m.clone());
        }

        // Ledger row + trace per turn, so agentic turns show in Activity like any inference.
        let store = PgGatewayStore {
            pool: self.state.pool.clone(),
            tenant_id: self.tenant,
        };
        let call = InferenceCall {
            id: Uuid::new_v4(),
            session_id: None,
            project_id: None,
            subject_id: Some(node),
            tier: None,
            capability: Capability::TextChat,
            chain_id: Some("chat".to_string()),
            adapter: resp
                .attempts
                .last()
                .map(|a| a.adapter.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            model: resp.model.clone().unwrap_or_default(),
            api_model_id: resp.attempts.last().map(|a| a.api_model_id.clone()),
            input_tokens: resp.usage.as_ref().map(|u| u.input_tokens),
            output_tokens: resp.usage.as_ref().map(|u| u.output_tokens),
            cost_usd: cost,
            cost_estimated: resp.estimated_cost.as_ref().map(|e| e.estimated), // §D LN-4
            duration_ms,
            status: if resp.success {
                CallStatus::Success
            } else {
                CallStatus::Failed
            },
            error_type: None,
            fallback_sequence: resp.attempts.len() as u8,
            recorded_at: Utc::now(),
            run_id: None,
            // gateway v0.17.0: torii builds this ledger row itself, as before; credential
            // source, caller attribution and hold settlement are not carried yet; the cost basis is.
            credential_source: None,
            caller_id: None,
            cost_basis: resp.attribution.as_deref().map(|a| a.cost_basis),
            charged_usd_micros: None,
            reservations: Vec::new(),
        };
        if store.insert_inference_call(&call).await.is_ok() {
            let stored_trace = build_trace(
                call.id,
                call.capability.clone(),
                &resp,
                duration_ms,
                call.recorded_at,
            );
            let _ = store.insert_execution_trace(&stored_trace).await;
        }

        // Tool calls → dispatch; otherwise the (redacted) final answer.
        if resp.tool_calls.is_empty() {
            let raw = resp.content.clone().unwrap_or_default();
            let answer = if self.mask {
                crate::redact::Redactor.redact(&raw).0
            } else {
                raw
            };
            Ok(TurnOutput::Answer(answer))
        } else {
            // Record the assistant's tool-call turn so the next turn's tool_results thread to it.
            {
                let mut msgs = self.messages.lock().unwrap();
                msgs.push(Message {
                    role: MessageRole::Assistant,
                    content: MessageContent::Text {
                        text: resp.content.clone().unwrap_or_default(),
                    },
                    tool_calls: resp.tool_calls.clone(),
                    attachments: Vec::new(),
                });
            }
            let calls = resp
                .tool_calls
                .iter()
                .map(|tc| ToolInvocation {
                    id: tc.id.clone(),
                    offered_name: tc.name.clone(),
                    arguments: tc.arguments.clone(),
                })
                .collect();
            Ok(TurnOutput::ToolCalls(calls))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req_with(content: &str) -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage {
                role: "user".into(),
                content: content.into(),
            }],
            model: None,
            chain: None,
            system: None,
            max_tokens: Some(16),
            space_id: None,
            tools: None,
        }
    }

    /// Only spend an operator key served is charged to the platform allowance: the serving
    /// attempt ran on the operator's credential, on a router that could reach it. A call served
    /// on the tenant's own key, or on a keyless router, charges nothing.
    #[test]
    fn only_spend_served_on_an_operator_key_counts_against_the_allowance() {
        use gateway::types::cost::Cost;
        use gateway::types::credential::CredentialSource;
        use gateway::types::trace::{Attempt, AttemptStatus};
        fn served_by(router: &str, source: CredentialSource) -> InferenceResponse {
            InferenceResponse {
                decisions: None,
                routing: None,
                success: true,
                content: Some("ok".into()),
                embeddings: None,
                transcription: None,
                audio: None,
                images: None,
                videos: None,
                model: Some("m".into()),
                usage: None,
                tool_calls: Vec::new(),
                estimated_cost: None,
                actual_cost: Some(Cost {
                    total_cost: 0.25,
                    ..Cost::zero()
                }),
                attribution: None,
                finish_reason: None,
                reranked: None,
                attempts: vec![Attempt {
                    sequence: 1,
                    adapter: router.into(),
                    model: "m".into(),
                    api_model_id: "m".into(),
                    status: AttemptStatus::Success,
                    duration_ms: 1,
                    tokens: None,
                    cost: None,
                    error: None,
                    fallback_triggered: false,
                    location: None,
                    credential_source: Some(source),
                }],
            }
        }
        let operator_routers = vec!["cloud".to_string()];
        let on_operator = served_by("cloud", CredentialSource::Operator);
        assert_eq!(operator_spend(&on_operator, &operator_routers, 1.0), 0.25);
        let on_own_key = served_by("cloud", CredentialSource::Caller);
        assert_eq!(operator_spend(&on_own_key, &operator_routers, 1.0), 0.0);
        let keyless = served_by("local", CredentialSource::Operator);
        assert_eq!(operator_spend(&keyless, &operator_routers, 1.0), 0.0);
    }

    // A 2-attempt response (primary failed → local fallback answered) becomes a trace whose
    // attempt chain preserves order + the fallback error, and whose status mirrors success —
    // the per-call "why this model" data Activity/Requests replay.
    #[test]
    fn build_trace_captures_the_attempt_chain() {
        use gateway::types::trace::{Attempt, AttemptStatus, RoutingDecision, TraceStatus};
        let decision = RoutingDecision {
            strategy: "price".into(),
            degraded: true,
            order: vec![],
            // SP-DEC-2: the measured order this call was given. `None` is "the caller
            // supplied no ranking", which is what this pre-System-One trace asserts.
            ranking: None,
        };

        fn attempt(
            sequence: u8,
            adapter: &str,
            model: &str,
            status: AttemptStatus,
            error: Option<&str>,
            fallback_triggered: bool,
        ) -> Attempt {
            Attempt {
                sequence,
                adapter: adapter.into(),
                model: model.into(),
                api_model_id: model.into(),
                status,
                duration_ms: 10,
                tokens: None,
                cost: None,
                error: error.map(|e| e.to_string()),
                fallback_triggered,
                location: None,
                credential_source: None,
            }
        }

        let resp = InferenceResponse {
            decisions: None,
            routing: Some(Box::new(decision.clone())),
            success: true,
            content: Some("hi".into()),
            embeddings: None,
            transcription: None,
            audio: None,
            images: None,
            videos: None,
            model: Some("gemma2:2b".into()),
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            attribution: None,
            finish_reason: None,
            reranked: None,
            attempts: vec![
                attempt(
                    1,
                    "anthropic",
                    "claude-sonnet-4-5",
                    AttemptStatus::Failed,
                    Some("429 rate limited"),
                    true,
                ),
                attempt(
                    2,
                    "ollama",
                    "gemma2:2b",
                    AttemptStatus::Success,
                    None,
                    false,
                ),
            ],
        };

        let call_id = Uuid::new_v4();
        let now = Utc::now();
        let stored = build_trace(call_id, Capability::TextChat, &resp, 1_500, now);
        // gateway 0.6+: the routing decision (strategy, degraded, ranked order) the engine made
        // is the other half of "why this model" — the trace must keep it, not drop it.
        assert_eq!(stored.trace.routing, Some(decision));

        assert_eq!(stored.inference_call_id, Some(call_id));
        assert_eq!(stored.trace.request_id, call_id.to_string());
        assert_eq!(stored.trace.duration_ms, 1_500);
        assert!(matches!(stored.trace.status, TraceStatus::Success));
        assert_eq!(stored.trace.attempts.len(), 2);
        // the first hop is the failed primary, carrying the error that triggered the fallback.
        assert_eq!(stored.trace.attempts[0].status, AttemptStatus::Failed);
        assert!(stored.trace.attempts[0].fallback_triggered);
        assert_eq!(
            stored.trace.attempts[0].error.as_deref(),
            Some("429 rate limited")
        );
        // the winning hop is the local fallback that actually answered.
        assert_eq!(stored.trace.attempts[1].adapter, "ollama");
        assert_eq!(stored.trace.attempts[1].status, AttemptStatus::Success);
    }

    // gateway v0.17.0 refuses `chain` + `model` without a `router` as `InvalidRequest`, which
    // the route would otherwise report as a 502 "upstream provider error" after reserving
    // budget. It is the caller's request that is wrong: a 400 that says so, before any spend.
    #[test]
    fn a_chain_and_a_model_together_are_refused_as_a_bad_request() {
        let mut both = req_with("hi");
        both.chain = Some("chat".into());
        both.model = Some("claude-sonnet-4-5".into());
        let (code, msg) = check_addressing(&both).expect_err("chain + model must be refused");
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(
            msg.contains("chain") && msg.contains("model"),
            "the message must name the conflict: {msg}"
        );

        let mut chain_only = req_with("hi");
        chain_only.chain = Some("chat".into());
        assert!(check_addressing(&chain_only).is_ok());
        let mut model_only = req_with("hi");
        model_only.model = Some("claude-sonnet-4-5".into());
        assert!(check_addressing(&model_only).is_ok());
        assert!(check_addressing(&req_with("hi")).is_ok());
    }

    /// A state whose pool reaches no database: every query fails, so a hold can never be taken,
    /// and any fail-closed DB step (model enablement, the budget reserve) answers 500. A 400 from
    /// a handler on this state therefore proves the addressing check ran before all of them.
    fn unreachable_db_state() -> SharedState {
        unreachable_db_state_with(crate::keys::TenantRouterPolicy::default())
    }

    /// [`unreachable_db_state`] with the given operator-key policy.
    fn unreachable_db_state_with(router_policy: crate::keys::TenantRouterPolicy) -> SharedState {
        unreachable_db_state_from(
            router_policy,
            crate::state::TenantKeyCache::new(None),
            false,
        )
    }

    /// [`unreachable_db_state`] with the given operator-key policy and, enabled, this tenant
    /// credential cache.
    fn unreachable_db_state_with_keys(
        router_policy: crate::keys::TenantRouterPolicy,
        tenant_keys: crate::state::TenantKeyCache,
    ) -> SharedState {
        unreachable_db_state_from(router_policy, tenant_keys, true)
    }

    fn unreachable_db_state_from(
        router_policy: crate::keys::TenantRouterPolicy,
        tenant_keys: crate::state::TenantKeyCache,
        byok_enabled: bool,
    ) -> SharedState {
        use gateway::adapters::AdapterRegistry;
        use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
        use std::sync::Arc;

        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_lazy("postgresql://postgres:postgres@127.0.0.1:1/postgres")
            .expect("a lazy pool never connects up front");
        let gateway = Arc::new(gateway::Gateway::new(
            Default::default(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        ));
        crate::state::test_state(pool, gateway, router_policy, tenant_keys, byok_enabled)
    }

    /// A state over `pool` whose engine runs `config` with no adapters registered.
    fn state_on(pool: sqlx::PgPool, config: gateway::types::config::GatewayConfig) -> SharedState {
        use gateway::adapters::AdapterRegistry;
        use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
        use std::sync::Arc;

        let gateway = Arc::new(gateway::Gateway::new(
            config,
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        ));
        crate::state::test_state(
            pool,
            gateway,
            Default::default(),
            crate::state::TenantKeyCache::new(None),
            false,
        )
    }

    fn tenant_claims() -> Claims {
        Claims {
            sub: Uuid::new_v4().to_string(),
            tenant_id: Some(Uuid::new_v4()),
            role_ids: Vec::new(),
            claims_version: 0,
            role: Some("authenticated".into()),
            exp: usize::MAX,
            aud: None,
        }
    }

    fn chain_and_model() -> ChatRequest {
        let mut req = req_with("hi");
        req.chain = Some("chat".into());
        req.model = Some("claude-sonnet-4-5".into());
        req
    }

    // The addressing refusal is wired into /v1/chat ahead of everything that touches the
    // database: governance, the budget reserve and the engine. Deleting the call, or moving it
    // below any of them, turns this 400 into a 500 (the unreachable DB fails closed).
    #[tokio::test]
    async fn post_chat_refuses_chain_and_model_before_any_budget_hold() {
        let err = post_chat(
            Extension(tenant_claims()),
            State(unreachable_db_state()),
            Json(chain_and_model()),
        )
        .await
        .expect_err("chain + model must be refused");
        assert_eq!(err.0, StatusCode::BAD_REQUEST, "{}", err.1);
        assert!(err.1.contains("either `chain` or `model`"), "{}", err.1);
    }

    // The same for /v1/chat/stream: a synchronous 400, the stream never opened, no hold taken.
    #[tokio::test]
    async fn post_chat_stream_refuses_chain_and_model_before_any_budget_hold() {
        let res = post_chat_stream(
            Extension(tenant_claims()),
            State(unreachable_db_state()),
            Json(chain_and_model()),
        )
        .await;
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .expect("an error body");
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("either `chain` or `model`"), "{body}");
    }

    /// A tenant whose org root carries a hard cap of `cap`: every caller resolves to it.
    async fn tenant_with_capped_root(pool: &sqlx::PgPool, cap: f64) -> (Uuid, Uuid) {
        let t = Uuid::new_v4();
        sqlx::query(
            "insert into core.tenants (id, name, slug, modified_by) \
             values ($1, 'priced-test', $2, 'priced-test')",
        )
        .bind(t)
        .bind(format!("priced-test-{t}"))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into core.unit_levels (tenant_id, level, label) values ($1, 0, 'Organization') \
             on conflict do nothing",
        )
        .bind(t)
        .execute(pool)
        .await
        .unwrap();
        let node: Uuid = sqlx::query_scalar(
            "insert into core.org_units (tenant_id, parent_id, level, name, is_personal, modified_by) \
             values ($1, null, 0, 'Organization', false, 'priced-test') returning id",
        )
        .bind(t)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into governance.nodes (tenant_id, id, org_unit_id, cap_amount, enforcement, modified_by) \
             values ($1, $2, $2, $3::numeric, 'hard', 'priced-test')",
        )
        .bind(t)
        .bind(node)
        .bind(cap)
        .execute(pool)
        .await
        .unwrap();
        (t, node)
    }

    /// A budgeted chat on a chain whose only model has no pricing is refused before dispatch,
    /// as the caller's 4xx naming the missing pricing, and nothing stays held or is spent.
    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn a_chat_on_an_unpriced_model_is_refused_before_dispatch() {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55322/postgres".into());
        let pool = sqlx::PgPool::connect(&url).await.expect("connect");
        let (tenant, node) = tenant_with_capped_root(&pool, 10.0).await;
        let config: gateway::types::config::GatewayConfig =
            serde_json::from_value(serde_json::json!({
                "routers": { "acme": { "url": "http://127.0.0.1:1" } },
                "models": { "paid-model": {
                    "id": "paid-model", "provider": "acme", "capabilities": ["text_chat"],
                    "context_window": 8192, "max_output_tokens": 1024, "pricing": null
                } },
                "chains": { "paid": {
                    "id": "paid", "capability": "text_chat",
                    "models": [{ "model": "paid-model", "router": "acme", "priority": 1 }],
                    "fallback_triggers": []
                } }
            }))
            .expect("the fixture config parses");
        let mut claims = tenant_claims();
        claims.tenant_id = Some(tenant);
        let mut req = req_with("hi");
        req.chain = Some("paid".into());

        let err = post_chat(
            Extension(claims),
            State(state_on(pool.clone(), config)),
            Json(req),
        )
        .await
        .expect_err("an unpriced model must be refused");
        assert_eq!(err.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", err.1);
        assert!(err.1.contains("no pricing"), "{}", err.1);

        // The hold is released (on its own task), and nothing is charged.
        let mut amounts = (f64::NAN, f64::NAN);
        for _ in 0..100 {
            amounts = sqlx::query_as(
                "select reserved_amount::float8, spent_amount::float8 from governance.nodes \
                  where tenant_id = $1 and id = $2",
            )
            .bind(tenant)
            .bind(node)
            .fetch_one(&pool)
            .await
            .unwrap();
            if amounts.0 == 0.0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            amounts,
            (0.0, 0.0),
            "(reserved, spent) after a refused call"
        );
    }

    /// A served response for the charge rule: one successful attempt on `plane`, with the
    /// engine's attribution for it.
    fn served(
        plane: gateway::types::config::Plane,
        basis: gateway::types::cost::CostBasis,
        cost: Option<f64>,
        charged_usd_micros: u64,
    ) -> InferenceResponse {
        use gateway::types::cost::{Attribution, Cost};
        use gateway::types::trace::{Attempt, AttemptStatus, ExecutionLocation};
        let cost = cost.map(|total| Cost {
            total_cost: total,
            ..Cost::zero()
        });
        InferenceResponse {
            decisions: None,
            routing: None,
            success: true,
            content: Some("hi".into()),
            embeddings: None,
            transcription: None,
            audio: None,
            images: None,
            videos: None,
            model: Some("m".into()),
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: cost.clone(),
            attribution: Some(Box::new(Attribution {
                call_id: Uuid::new_v4(),
                router: "r".into(),
                model: "m".into(),
                api_model_id: "m".into(),
                usage: None,
                cost,
                cost_basis: basis,
                cost_estimated: None,
                charged_usd_micros,
                credential_source: None,
            })),
            finish_reason: None,
            reranked: None,
            attempts: vec![Attempt {
                sequence: 1,
                adapter: "r".into(),
                model: "m".into(),
                api_model_id: "m".into(),
                status: AttemptStatus::Success,
                duration_ms: 10,
                tokens: None,
                cost: None,
                error: None,
                fallback_triggered: false,
                location: Some(ExecutionLocation {
                    plane,
                    region: None,
                }),
                credential_source: None,
            }],
        }
    }

    /// A cloud call with no known price is never charged $0.
    #[test]
    fn an_unpriced_cloud_call_is_never_charged_zero() {
        use gateway::types::{config::Plane, cost::CostBasis};
        let resp = served(Plane::Cloud, CostBasis::Unpriced, None, 0);
        assert_eq!(
            metered_cost(&resp, 0.05),
            0.05,
            "charged the reserved worst case"
        );
    }

    /// A cloud call that reported no usage is never charged $0.
    #[test]
    fn an_unmetered_cloud_call_is_never_charged_zero() {
        use gateway::types::{config::Plane, cost::CostBasis};
        let resp = served(Plane::Cloud, CostBasis::Unmetered, None, 0);
        assert_eq!(
            metered_cost(&resp, 0.05),
            0.05,
            "charged the reserved worst case"
        );
        // The engine's presumption stands when it is the larger figure.
        let resp = served(Plane::Cloud, CostBasis::Unmetered, None, 80_000);
        assert_eq!(metered_cost(&resp, 0.05), 0.08);
    }

    /// A priced call is charged exactly what it cost.
    #[test]
    fn a_priced_call_is_charged_its_cost() {
        use gateway::types::{config::Plane, cost::CostBasis};
        let resp = served(Plane::Cloud, CostBasis::Priced, Some(0.0123), 12_300);
        assert_eq!(metered_cost(&resp, 0.05), 0.0123);
    }

    /// A call served on the local plane costs nothing, whatever the engine knew of its price.
    #[test]
    fn a_local_call_is_charged_zero() {
        use gateway::types::{config::Plane, cost::CostBasis};
        for basis in [CostBasis::Priced, CostBasis::Unpriced, CostBasis::Unmetered] {
            let resp = served(Plane::Local, basis, Some(0.0), 0);
            assert_eq!(metered_cost(&resp, 0.05), 0.0, "{basis:?}");
        }
    }

    /// A policy over one key-requiring router (`anthropic`) and one keyless one (`ollama`),
    /// with no operator-key allowance.
    fn anthropic_requires_a_credential() -> crate::keys::TenantRouterPolicy {
        let mut config = gateway::types::config::GatewayConfig::default();
        for (name, env) in [("anthropic", Some("ANTHROPIC_API_KEY")), ("ollama", None)] {
            config.routers.insert(
                name.into(),
                gateway::types::config::RouterConfig {
                    adapter: None,
                    url: "http://localhost".into(),
                    api_key_env: env.map(str::to_string),
                    api_key: None,
                    bearer_token: None,
                    enabled: true,
                    timeout_ms: None,
                    headers: Default::default(),
                    plane: Default::default(),
                },
            );
        }
        crate::keys::apply_operator_allowance(&mut config, &crate::keys::OperatorKeyAllowance::None)
    }

    // Every tenant call path resolves credentials through `inject_tenant_credentials`; a tenant
    // with no credential of its own leaves it routed away from every key-requiring router.
    #[tokio::test]
    async fn a_tenant_without_credentials_is_routed_only_to_routers_it_can_use() {
        let state = unreachable_db_state_with(anthropic_requires_a_credential());
        let (mut ireq, _) = build_inference_request(&req_with("hi"), true, true);

        let creds = inject_tenant_credentials(&state, Some(Uuid::new_v4()), &mut ireq).await;
        assert!(creds.excluded);

        let ignored = ireq
            .routing
            .and_then(|r| r.ignore)
            .map(|set| set.routers)
            .unwrap_or_default();
        assert_eq!(ignored, vec!["anthropic".to_string()]);
    }

    // A credential shortfall is the caller's to fix: a typed 4xx that names the remedy, not a
    // 502 that reads as a provider outage.
    #[test]
    fn a_credential_shortfall_is_a_typed_connect_a_provider_refusal() {
        let shortfall = gateway::types::error::GatewayError::AllGated {
            resume_after: None,
            skipped: vec![],
            human_action: Some(gateway::types::error::HumanAction::ProvideCredential),
            attempts_detail: vec![],
            attribution: None,
        };
        let excluded = TenantCredentials {
            excluded: true,
            ..Default::default()
        };
        let (code, body) = engine_error(&shortfall, &excluded);
        assert_eq!(code, StatusCode::FORBIDDEN);
        let body: serde_json::Value = serde_json::from_str(&body).expect("a JSON body");
        assert_eq!(body["code"], "provider_not_connected");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Connections"),
            "{body}"
        );

        let outage = gateway::types::error::GatewayError::Timeout {
            adapter: "anthropic".into(),
            model: "claude-sonnet-4-5".into(),
            duration_ms: 1,
        };
        assert_eq!(engine_error(&outage, &excluded).0, StatusCode::BAD_GATEWAY);
    }

    /// A tenant credential cache whose vault store reaches no database: every lookup fails.
    fn unreachable_credential_store() -> crate::state::TenantKeyCache {
        use base64::Engine;
        let kek = vault::EnvKekProvider::from_base64(
            &base64::engine::general_purpose::STANDARD.encode([7u8; 32]),
            vault::Profile::Dev,
        )
        .expect("a 32-byte KEK");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy("postgresql://postgres:postgres@127.0.0.1:1/postgres")
            .expect("a lazy pool never connects up front");
        crate::state::TenantKeyCache::new(Some(vault::Vault::new(
            crate::state::GatewayKek::Env(kek),
            vault::PostgresVaultStore::new(pool),
        )))
    }

    /// The engine's answer when the policy excluded every candidate.
    fn excluded_shortfall() -> gateway::types::error::GatewayError {
        gateway::types::error::GatewayError::NoCandidates {
            capability: gateway::types::capability::Capability::TextChat,
            skipped: vec![format!(
                "anthropic:claude-sonnet-4-5 — {}",
                gateway::SkipReason::ExcludedByPolicy
            )],
        }
    }

    fn assert_credential_service_unavailable((code, body): (StatusCode, String)) {
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("a JSON body");
        assert_eq!(body["code"], "credential_service_unavailable");
    }

    // A tenant whose credentials could not be read may well have connected a provider: the
    // answer is a service error, not a "connect a provider" remedy it has already applied.
    #[tokio::test]
    async fn an_unreadable_credential_store_answers_credential_service_unavailable() {
        let state = unreachable_db_state_with_keys(
            anthropic_requires_a_credential(),
            unreachable_credential_store(),
        );
        let (mut ireq, _) = build_inference_request(&req_with("hi"), true, true);

        let creds = inject_tenant_credentials(&state, Some(Uuid::new_v4()), &mut ireq).await;

        assert_credential_service_unavailable(engine_error(&excluded_shortfall(), &creds));
    }

    // With tenant credentials unavailable on this instance (no KEK), no tenant's connected
    // provider can be used — the same service error, not "connect a provider".
    #[tokio::test]
    async fn with_tenant_credentials_disabled_a_shortfall_answers_credential_service_unavailable() {
        let state = unreachable_db_state_with(anthropic_requires_a_credential());
        let (mut ireq, _) = build_inference_request(&req_with("hi"), true, true);

        let creds = inject_tenant_credentials(&state, Some(Uuid::new_v4()), &mut ireq).await;

        assert_credential_service_unavailable(engine_error(&excluded_shortfall(), &creds));
    }

    // A provider connected on another gateway instance is used by the next call on this one:
    // a tenant with no credentials yet is not remembered as having none.
    #[tokio::test]
    #[ignore = "requires a database (DATABASE_URL)"]
    async fn a_provider_connected_on_another_instance_serves_the_next_call_here() {
        use base64::Engine;
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55322/postgres".into());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .expect("connect the database");
        let kek_b64 = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        let cache = || {
            let kek = vault::EnvKekProvider::from_base64(&kek_b64, vault::Profile::Dev)
                .expect("a 32-byte KEK");
            crate::state::TenantKeyCache::new(Some(vault::Vault::new(
                crate::state::GatewayKek::Env(kek),
                vault::PostgresVaultStore::new(pool.clone()),
            )))
        };
        let tenant = Uuid::new_v4();
        sqlx::query(
            "insert into core.tenants (id, name, slug, modified_by) \
             values ($1, 'gw-cross-instance', $2, 'test')",
        )
        .bind(tenant)
        .bind(format!("gw-cross-instance-{tenant}"))
        .execute(&pool)
        .await
        .unwrap();
        let router: Uuid =
            sqlx::query_scalar("select id from catalog.routers where name = 'anthropic'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let key = format!("sk-{}", "cross-instance-5a4b3c2d1e");

        let here = unreachable_db_state_with_keys(anthropic_requires_a_credential(), cache());
        let elsewhere = cache();

        let (mut first, _) = build_inference_request(&req_with("hi"), true, true);
        inject_tenant_credentials(&here, Some(tenant), &mut first).await;
        assert!(!first.credentials.contains_key("anthropic"));

        elsewhere
            .store(tenant, router, Some("byok"), &key, "tester")
            .await
            .unwrap();

        let (mut next, _) = build_inference_request(&req_with("hi"), true, true);
        let creds = inject_tenant_credentials(&here, Some(tenant), &mut next).await;
        let served_on = next.credentials.get("anthropic").cloned();

        for stmt in [
            "delete from keyvault.router_credentials where tenant_id = $1",
            "delete from keyvault.tenant_key_archive where tenant_id = $1",
            "delete from keyvault.tenant_keys where tenant_id = $1",
            "delete from core.tenants where id = $1",
        ] {
            sqlx::query(stmt).bind(tenant).execute(&pool).await.unwrap();
        }
        assert_eq!(served_on, Some(key));
        assert!(!creds.excluded);
    }

    // The masking toggle must actually gate C4 redaction: on → secrets stripped from
    // input (redaction count > 0); off → content egresses verbatim (count == 0).
    #[test]
    fn masking_gates_input_redaction() {
        let secret = "my key is AKIAIOSFODNN7EXAMPLE"; // canonical AWS example key
        let (_, on) = build_inference_request(&req_with(secret), true, true);
        assert!(on > 0, "masking on must redact the AWS key");
        let (_, off) = build_inference_request(&req_with(secret), false, true);
        assert_eq!(off, 0, "masking off must not redact");
    }

    /// Onboard a fresh owner through `/rpc/orgs/create` on `state`; returns (tenant, owner).
    async fn onboarded_org(state: &SharedState) -> (Uuid, Uuid) {
        let actor = Uuid::new_v4();
        sqlx::query("insert into core.profiles (id) values ($1)")
            .bind(actor)
            .execute(&state.pool)
            .await
            .unwrap();
        let claims = Claims {
            sub: actor.to_string(),
            tenant_id: None,
            role_ids: Vec::new(),
            claims_version: 0,
            role: Some("authenticated".into()),
            exp: usize::MAX,
            aud: None,
        };
        let res = crate::routes::rpc::orgs_create(
            Extension(claims),
            State(state.clone()),
            Json(crate::routes::rpc::CreateOrg {
                name: format!("Allowance Org {actor}"),
            }),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let tenant =
            sqlx::query_scalar("select tenant_id from core.memberships where profile_id=$1")
                .bind(actor)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        (tenant, actor)
    }

    /// Remove an org from [`onboarded_org`]; its audit rows are append-only, so they are removed
    /// with triggers off (superuser test role).
    async fn drop_org(pool: &sqlx::PgPool, tenant: Uuid, actor: Uuid) {
        let mut tx = pool.begin().await.unwrap();
        // Only the append-only audit rows need triggers off; everything else is deleted with
        // them on, so the foreign-key cascades still run.
        for sql in [
            "set local session_replication_role = replica",
            "delete from audit.audit_events where tenant_id = $1",
            "set local session_replication_role = origin",
        ] {
            let q = sqlx::query(sql);
            let q = if sql.contains("$1") {
                q.bind(tenant)
            } else {
                q
            };
            q.execute(&mut *tx).await.unwrap();
        }
        sqlx::query("delete from core.profiles where id = $1")
            .bind(actor)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("delete from core.tenants where id = $1")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    fn owner_claims(tenant: Uuid, actor: Uuid) -> Claims {
        Claims {
            sub: actor.to_string(),
            tenant_id: Some(tenant),
            role_ids: Vec::new(),
            claims_version: 1,
            role: Some("authenticated".into()),
            exp: usize::MAX,
            aud: None,
        }
    }

    /// The operator's provider keys serve a tenant only within its platform allowance. A new org
    /// (allowance $0, no credential of its own) on a router the operator allows is refused with
    /// the remedy, and the provider is never called; with an allowance it is served.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn operator_keys_serve_a_tenant_only_within_its_platform_allowance() {
        use crate::keys::tests::{calls, engine, CLOUD};
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55322/postgres".into());
        let pool = sqlx::PgPool::connect(&url)
            .await
            .expect("connect DATABASE_URL");
        let (gw, policy, seen) = engine(&[CLOUD], &crate::keys::OperatorKeyAllowance::All).await;
        let state = crate::state::test_state(
            pool.clone(),
            std::sync::Arc::new(gw),
            policy,
            crate::state::TenantKeyCache::new(None),
            true, // tenant credentials enabled; this tenant has none
        );
        let (tenant, actor) = onboarded_org(&state).await;
        // Budget is not what this is about: give the org's own root budget room.
        sqlx::query("update governance.nodes set cap_amount = 10 where tenant_id = $1")
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
        let chain_req = || {
            let mut req = req_with("hi");
            req.chain = Some("chat".into());
            req
        };

        let refused = post_chat(
            Extension(owner_claims(tenant, actor)),
            State(state.clone()),
            Json(chain_req()),
        )
        .await;
        let calls_at_zero = calls(&seen, CLOUD);

        sqlx::query("update governance.platform_allowances set amount = 1 where tenant_id = $1")
            .bind(tenant)
            .execute(&pool)
            .await
            .unwrap();
        let served = post_chat(
            Extension(owner_claims(tenant, actor)),
            State(state.clone()),
            Json(chain_req()),
        )
        .await;
        let reserved: f64 = sqlx::query_scalar(
            "select reserved_amount::float8 from governance.platform_allowances where tenant_id=$1",
        )
        .bind(tenant)
        .fetch_one(&pool)
        .await
        .unwrap();
        drop_org(&pool, tenant, actor).await;

        let (code, body) = refused.expect_err("a $0 allowance must not be served on operator keys");
        assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("platform_allowance_exhausted"), "{body}");
        assert_eq!(calls_at_zero, 0, "the provider must not be called");

        let served = served.expect("within the allowance the operator key serves the call");
        assert_eq!(served.0.content, "ok");
        assert_eq!(calls(&seen, CLOUD), 1);
        assert_eq!(reserved, 0.0, "the call's hold must be settled");
    }

    /// A call refused for want of a provider is recorded in the tenant's audit log with the
    /// reason: `platform_allowance_exhausted` where the operator's key is allowed but the
    /// allowance is spent, `provider_not_connected` where operator keys serve no tenant.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn a_call_refused_for_want_of_a_provider_is_audited_with_its_reason() {
        use crate::keys::tests::{engine, CLOUD};
        use crate::keys::OperatorKeyAllowance;
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55322/postgres".into());
        let pool = sqlx::PgPool::connect(&url)
            .await
            .expect("connect DATABASE_URL");

        for (allowance, code) in [
            (OperatorKeyAllowance::All, "platform_allowance_exhausted"),
            (OperatorKeyAllowance::None, "provider_not_connected"),
        ] {
            let (gw, policy, _seen) = engine(&[CLOUD], &allowance).await;
            let state = crate::state::test_state(
                pool.clone(),
                std::sync::Arc::new(gw),
                policy,
                crate::state::TenantKeyCache::new(None),
                true, // tenant credentials enabled; this tenant has none
            );
            let (tenant, actor) = onboarded_org(&state).await;
            sqlx::query("update governance.nodes set cap_amount = 10 where tenant_id = $1")
                .bind(tenant)
                .execute(&pool)
                .await
                .unwrap();
            let mut req = req_with("hi");
            req.chain = Some("chat".into());
            let refused = post_chat(
                Extension(owner_claims(tenant, actor)),
                State(state.clone()),
                Json(req),
            )
            .await;
            let audited: Vec<(Option<Uuid>, Option<String>)> = sqlx::query_as(
                "select actor_id, data->>'code' from audit.audit_events \
                  where tenant_id = $1 and action = 'inference.refused'",
            )
            .bind(tenant)
            .fetch_all(&pool)
            .await
            .unwrap();
            drop_org(&pool, tenant, actor).await;

            let (status, body) = refused.expect_err("the call must be refused");
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(body.contains(code), "{body}");
            assert_eq!(
                audited,
                vec![(Some(actor), Some(code.to_string()))],
                "{allowance}: the refusal must be audited with its reason"
            );
        }
    }

    /// A connection to the test database (DATABASE_URL).
    async fn test_pool() -> sqlx::PgPool {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55322/postgres".into());
        sqlx::PgPool::connect(&url)
            .await
            .expect("connect DATABASE_URL")
    }

    /// A newly onboarded org on `gw`, with room in its own root budget and `allowance` USD of
    /// platform allowance.
    async fn org_with_allowance(
        pool: &sqlx::PgPool,
        gw: gateway::Gateway,
        policy: crate::keys::TenantRouterPolicy,
        allowance: f64,
    ) -> (SharedState, Uuid, Uuid) {
        let state = crate::state::test_state(
            pool.clone(),
            std::sync::Arc::new(gw),
            policy,
            crate::state::TenantKeyCache::new(None),
            true, // tenant credentials enabled; this tenant has none
        );
        let (tenant, actor) = onboarded_org(&state).await;
        sqlx::query("update governance.nodes set cap_amount = 10 where tenant_id = $1")
            .bind(tenant)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("update governance.platform_allowances set amount = $2 where tenant_id = $1")
            .bind(tenant)
            .bind(allowance)
            .execute(pool)
            .await
            .unwrap();
        (state, tenant, actor)
    }

    /// `(spent_amount, reserved_amount)` of the tenant's platform allowance.
    async fn allowance_use(pool: &sqlx::PgPool, tenant: Uuid) -> (f64, f64) {
        sqlx::query_as(
            "select spent_amount::float8, reserved_amount::float8 \
               from governance.platform_allowances where tenant_id = $1",
        )
        .bind(tenant)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn chat_chain_req() -> ChatRequest {
        let mut req = req_with("hi");
        req.chain = Some("chat".into());
        req
    }

    /// The quality judge is held to the platform allowance like any other tenant call: on a
    /// $0 allowance, a judge chain served on the operator's key never reaches the provider;
    /// within an allowance it is served.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn the_judge_is_served_on_operator_keys_only_within_the_platform_allowance() {
        use crate::keys::tests::{calls, engine, CLOUD};
        let pool = test_pool().await;
        let judge = |state: SharedState, tenant, actor| async move {
            crate::routes::judge::post_judge(
                Extension(owner_claims(tenant, actor)),
                State(state),
                Json(crate::routes::judge::JudgeRequest {
                    question: "q".into(),
                    answers: vec![crate::routes::judge::JudgeAnswer {
                        id: "a".into(),
                        content: "an answer".into(),
                    }],
                }),
            )
            .await
        };

        let (gw, policy, seen) = engine(&[CLOUD], &crate::keys::OperatorKeyAllowance::All).await;
        let (state, tenant, actor) = org_with_allowance(&pool, gw, policy, 0.0).await;
        let at_zero = judge(state, tenant, actor).await;
        let calls_at_zero = calls(&seen, CLOUD);
        drop_org(&pool, tenant, actor).await;

        let (gw, policy, seen) = engine(&[CLOUD], &crate::keys::OperatorKeyAllowance::All).await;
        let (state, tenant, actor) = org_with_allowance(&pool, gw, policy, 1.0).await;
        let within = judge(state, tenant, actor).await;
        let calls_within = calls(&seen, CLOUD);
        let (spent, reserved) = allowance_use(&pool, tenant).await;
        drop_org(&pool, tenant, actor).await;

        assert!(
            at_zero.is_ok(),
            "an unjudged answer scores null, not an error"
        );
        assert_eq!(
            calls_at_zero, 0,
            "a $0 allowance must not reach the provider"
        );
        assert!(within.is_ok());
        assert!(calls_within > 0, "within the allowance the judge is served");
        assert!(spent > 0.0, "the judge's operator-key spend is charged");
        assert_eq!(reserved, 0.0, "the judge's holds are settled");
    }

    /// Spend served on the operator's key is charged to the platform allowance at its priced
    /// cost.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn a_priced_call_on_an_operator_key_charges_its_cost_to_the_allowance() {
        use crate::keys::tests::{engine_with_options, EngineOptions, CLOUD};
        let pool = test_pool().await;
        let options = EngineOptions {
            per_request_usd: Some(0.002),
            ..Default::default()
        };
        let (gw, policy, _seen) =
            engine_with_options(&[CLOUD], &crate::keys::OperatorKeyAllowance::All, options).await;
        let (state, tenant, actor) = org_with_allowance(&pool, gw, policy, 1.0).await;
        let served = post_chat(
            Extension(owner_claims(tenant, actor)),
            State(state),
            Json(chat_chain_req()),
        )
        .await;
        let (spent, reserved) = allowance_use(&pool, tenant).await;
        drop_org(&pool, tenant, actor).await;

        assert!(
            served.is_ok(),
            "within the allowance the operator key serves the call"
        );
        assert!((spent - 0.002).abs() < 1e-9, "spent {spent}");
        assert_eq!(reserved, 0.0);
    }

    /// #75 HTTP smoke (handler level, the shape CI runs): a priced chat on the operator
    /// key lands exactly one ledger row and charges the allowance; once the allowance is
    /// exhausted the next chat is refused (typed 403 `platform_allowance_exhausted`,
    /// DECISIONS §12 (c)) and writes no further ledger row.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn chat_smoke_ledger_row_then_exhausted_allowance_refused() {
        use crate::keys::tests::{engine_with_options, EngineOptions, CLOUD};

        let pool = test_pool().await;
        let options = EngineOptions {
            per_request_usd: Some(0.002),
            ..Default::default()
        };
        let (gw, policy, _seen) =
            engine_with_options(&[CLOUD], &crate::keys::OperatorKeyAllowance::All, options).await;
        let (state, tenant, actor) = org_with_allowance(&pool, gw, policy, 0.002).await;
        let ledger_rows = |pool: sqlx::PgPool, tenant: Uuid| async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from metering.inference_calls where tenant_id = $1",
            )
            .bind(tenant)
            .fetch_one(&pool)
            .await
            .unwrap()
        };

        let first = post_chat(
            Extension(owner_claims(tenant, actor)),
            State(state.clone()),
            Json(chat_chain_req()),
        )
        .await;
        let rows_after_first = ledger_rows(pool.clone(), tenant).await;
        let (spent_after_first, _) = allowance_use(&pool, tenant).await;

        let second = post_chat(
            Extension(owner_claims(tenant, actor)),
            State(state),
            Json(chat_chain_req()),
        )
        .await;
        let rows_after_second = ledger_rows(pool.clone(), tenant).await;
        drop_org(&pool, tenant, actor).await;

        assert!(first.is_ok(), "first chat within allowance must serve");
        assert_eq!(
            rows_after_first, 1,
            "exactly one ledger row for the served call"
        );
        assert!(
            (spent_after_first - 0.002).abs() < 1e-9,
            "allowance charged: {spent_after_first}"
        );
        match second {
            Err((code, _msg)) => assert_eq!(
                code,
                axum::http::StatusCode::FORBIDDEN,
                "exhausted allowance must refuse (typed platform_allowance_exhausted)"
            ),
            Ok(_) => panic!("exhausted allowance must refuse, not serve"),
        }
        assert_eq!(rows_after_second, 1, "a refused call writes no ledger row");
    }

    /// A call served on the operator's key whose cost is unknown (an unpriced model, or no
    /// usage reported) is charged the hold it reserved, never nothing.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn an_operator_served_call_of_unknown_cost_is_charged_its_hold() {
        use crate::keys::tests::{engine, CLOUD};
        let pool = test_pool().await;
        let (gw, policy, _seen) = engine(&[CLOUD], &crate::keys::OperatorKeyAllowance::All).await;
        let (state, tenant, actor) = org_with_allowance(&pool, gw, policy, 1.0).await;
        let served = post_chat(
            Extension(owner_claims(tenant, actor)),
            State(state),
            Json(chat_chain_req()),
        )
        .await;
        let (spent, reserved) = allowance_use(&pool, tenant).await;
        drop_org(&pool, tenant, actor).await;

        assert!(
            served.is_ok(),
            "within the allowance the operator key serves the call"
        );
        assert!(
            spent > 0.0,
            "an unpriced operator-served call must not be free"
        );
        assert_eq!(reserved, 0.0);
    }

    /// A call abandoned after its allowance hold was taken (the client went away) still
    /// settles the hold: nothing stays reserved, and the possibly-served call is charged.
    #[tokio::test]
    #[ignore = "requires a database with the torii schema (DATABASE_URL)"]
    async fn an_abandoned_call_settles_its_allowance_hold() {
        use crate::keys::tests::{calls, engine_with_options, EngineOptions, CLOUD};
        let pool = test_pool().await;
        let options = EngineOptions {
            delay: Some(std::time::Duration::from_secs(5)),
            ..Default::default()
        };
        let (gw, policy, seen) =
            engine_with_options(&[CLOUD], &crate::keys::OperatorKeyAllowance::All, options).await;
        let (state, tenant, actor) = org_with_allowance(&pool, gw, policy, 1.0).await;

        let abandoned = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            post_chat(
                Extension(owner_claims(tenant, actor)),
                State(state),
                Json(chat_chain_req()),
            ),
        )
        .await;
        let reached_provider = calls(&seen, CLOUD);
        let mut used = allowance_use(&pool, tenant).await;
        // The call runs on its hold's own task and settles when the provider answers
        // (5s delay above), so poll past it, not past the abandonment.
        for _ in 0..50 {
            if used.1 == 0.0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            used = allowance_use(&pool, tenant).await;
        }
        drop_org(&pool, tenant, actor).await;

        assert!(
            abandoned.is_err(),
            "the call must have been abandoned mid-flight"
        );
        assert_eq!(
            reached_provider, 1,
            "the hold was taken and the provider reached"
        );
        let (spent, reserved) = used;
        assert_eq!(
            reserved, 0.0,
            "an abandoned call must not leave its hold reserved"
        );
        assert!(
            spent > 0.0,
            "an abandoned call is charged what it may have spent"
        );
    }
}

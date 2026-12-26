//! C6 LLM-as-judge (P6). An **opt-in, metered** quality signal: after a chat response
//! is persisted, if the `quality-judge` feature is enabled for the tenant, a background
//! task asks a model on the operator-configured judge chain (`TORII_JUDGE_CHAIN`, `judge` as
//! the fallback — the seeded `judge` chain runs hosted models, served on the tenant's BYOK
//! credentials) to score the response 0..1. The judge is itself inference (C6-a): it reserves +
//! commits its own budget hold and writes its own `inference_calls` row (`tier='judge'`).
//! The score is recorded as an `implicit` `judge_score` `quality_signals` row keyed to
//! the JUDGED call. Ships **default-off**; runs async so it never adds latency to the
//! user's response, and it can never fail or delay that response.

use gateway::store::{CallStatus, GatewayStore, InferenceCall};
use gateway::types::{
    capability::Capability,
    config::FallbackChainConfig,
    request::{InferenceRequest, Message, MessageRole, Payload},
};
use uuid::Uuid;

use crate::{state::SharedState, store::PgGatewayStore};

/// Is the `quality-judge` feature enabled for this tenant? Default-off: on only when a
/// workspace-scoped `feature_policies` row sets `default-on` or `user-overridable`.
pub async fn judge_enabled(state: &SharedState, tenant: Uuid) -> bool {
    // §D Phase 4: read the resolved workspace state through the feature_governance_for_tenant
    // shield (policy_state already reflects the fold's feature_id keying; `slug` stays the API key).
    // Filter to a non-null policy_state so a tenant with no 'quality-judge' policy yields None
    // (→ default-off), preserving the prior fetch_optional semantics.
    let st: Option<String> = sqlx::query_scalar(
        "select policy_state::text from governance.feature_governance_for_tenant \
          where tenant_id = $1 and slug = 'quality-judge' and policy_state is not null",
    )
    .bind(tenant)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    matches!(st.as_deref(), Some("default-on") | Some("user-overridable"))
}

/// Extract the first `0..1` float from the judge output; clamp to `[0,1]`.
fn parse_score(s: &str) -> Option<f64> {
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
        } else if !num.is_empty() {
            break;
        }
    }
    num.parse::<f64>().ok().map(|v| v.clamp(0.0, 1.0))
}

/// Build the single-line judge prompt. gemma4-via-ollama returns empty completions for
/// multi-line evaluation prompts but answers the single-line form (verified empirically);
/// inputs are truncated so a huge conversation can't blow the judge prompt.
fn judge_prompt(question: &str, answer: &str) -> String {
    format!(
        "Rate the quality of the assistant's answer from 0.0 to 1.0. Reply with ONLY the number. User: {} Assistant: {} Score:",
        question.chars().take(1200).collect::<String>().replace('\n', " "),
        answer.chars().take(1200).collect::<String>().replace('\n', " "),
    )
}

/// The outcome of one judge run — primitives only (no engine response type leaks out), so
/// both the background auto-judge and the synchronous `/v1/judge` endpoint reuse it.
pub struct JudgeRun {
    pub score: Option<f64>,
    pub cost: f64,
    pub raw: String,
    pub duration_ms: u64,
    pub model: String,
    pub adapter: String,
    pub api_model_id: Option<String>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub success: bool,
    pub attempts: u8,
    /// The engine's cost basis for the last judge call, for its ledger row.
    pub cost_basis: Option<gateway::types::cost::CostBasis>,
}

/// Check the configured judge chain at boot: it must exist (an active chain with active
/// members) and be a chat chain. The `Err` is the operator-facing reason.
pub fn check_judge_chain(name: &str, chain: Option<&FallbackChainConfig>) -> Result<(), String> {
    let chain = chain.ok_or_else(|| {
        format!(
            "judge chain '{name}' is not configured \
             (no active chain with active members in the catalog)"
        )
    })?;
    if chain.capability != Capability::TextChat {
        return Err(format!(
            "judge chain '{name}' is a {:?} chain, not a chat chain",
            chain.capability
        ));
    }
    Ok(())
}

/// The judge's inference request for one question/answer pair, on `chain`.
fn judge_request(chain: &str, question: &str, answer: &str) -> InferenceRequest {
    // Enough output budget for a reasoning model (a local gemma4, say) to finish its
    // chain-of-thought and emit the final score — else `content` comes back empty.
    InferenceRequest {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some(chain.to_string()),
        payload: Payload::Chat {
            messages: vec![Message::text(
                MessageRole::User,
                judge_prompt(question, answer),
            )],
            system: None,
            max_tokens: Some(512),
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
        // Budget-gated in execute_judge unless an operator key could serve.
        budget: None,
        auth: None,
        panel: None,
        consensus: None,
        // Internal quality scorer on the configured judge chain — keep it resilient
        // regardless of the workspace's user-facing fallback policy.
        allow_fallback: true,
        // Filled with the tenant's own provider credentials in execute_judge.
        credentials: Default::default(),
        // SP-ROUTE-1: no per-request routing preferences — the judge chain's own
        // order is the policy. None ⇒ the engine's default strategy.
        routing: None,
        correlation_id: None,
        timeout_ms: None,
        // gateway v0.17.0: no ledger session/project, and a candidate without a
        // `credentials` entry is served on the router's own key (the pre-v0.17 policy).
        session_id: None,
        project_id: None,
        credential_policy: Default::default(),
    }
}

/// Run the judge chain for one question/answer pair (single retry on an empty/unparseable
/// score — small local models occasionally return an empty completion). The judge is a call
/// made for `tenant`: served on the tenant's own credentials and held to the tenant's
/// platform allowance (`crate::routes::chat::execute_within_allowance`) like any tenant
/// call. NO budget reserve, NO persistence — the caller owns those. Returns `None` only
/// if the answer was empty or the judge produced no response at all.
pub async fn execute_judge(
    state: &SharedState,
    tenant: Uuid,
    question: &str,
    answer: &str,
) -> Option<JudgeRun> {
    if answer.trim().is_empty() {
        return None;
    }

    // The worst case of one judge call (~4 chars/token, as the chat reserve estimates
    // it): what a call whose cost is unknown is charged.
    let worst_case = crate::budgets::estimate(
        (judge_prompt(question, answer).chars().count() / 4) as u32,
        512,
    );
    let mut ireq = judge_request(&state.judge_chain, question, answer);
    if state.router_policy.operator_routers(&ireq).is_empty() {
        ireq.budget = Some(worst_case);
    }

    let mut creds =
        crate::routes::chat::inject_tenant_credentials(state, Some(tenant), &mut ireq).await;
    let estimate = crate::budgets::estimate(200, 512);

    let start = std::time::Instant::now();
    let mut cost = 0.0;
    let mut raw = String::new();
    let mut score = None;
    let mut last = None;
    for _ in 0..2 {
        match crate::routes::chat::execute_within_allowance(
            state, tenant, &mut ireq, &mut creds, estimate,
        )
        .await
        {
            Ok(r) => {
                cost += crate::routes::chat::metered_cost(&r, worst_case);
                raw = r.content.clone().unwrap_or_default();
                score = parse_score(&raw);
                last = Some(r);
                if score.is_some() {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!("judge: execute failed: {e}");
                break;
            }
        }
    }
    let r = last?;
    Some(JudgeRun {
        score,
        cost,
        raw,
        duration_ms: start.elapsed().as_millis() as u64,
        model: r.model.clone().unwrap_or_default(),
        adapter: r
            .attempts
            .last()
            .map(|a| a.adapter.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        api_model_id: r.attempts.last().map(|a| a.api_model_id.clone()),
        input_tokens: r.usage.as_ref().map(|u| u.input_tokens),
        output_tokens: r.usage.as_ref().map(|u| u.output_tokens),
        success: r.success,
        attempts: r.attempts.len() as u8,
        cost_basis: r.attribution.as_deref().map(|a| a.cost_basis),
    })
}

/// Run the judge for a completed call (spawned; best-effort). Reserves budget → runs
/// the judge inference on the `judge` chain → commits → persists the judge's own
/// `inference_calls` row → records the `judge_score` signal on the judged call.
pub async fn judge_response(
    state: SharedState,
    tenant: Uuid,
    node: Uuid,
    judged_call_id: Uuid,
    question: String,
    answer: String,
) {
    // Nothing to score if the answer came back empty (a flaky local model can do this).
    if answer.trim().is_empty() {
        return;
    }

    // 1. Budget reserve for the judge call (metered through C3 like any inference), with
    //    room for the 512 output tokens a reasoning judge needs to reach its score.
    let est = crate::budgets::estimate(200, 512);
    let hold = match crate::budgets::reserve(&state.pool, tenant, node, est, None).await {
        Ok(h) => h,
        // over budget / no node → skip judging (never block, never overspend).
        Err(_) => return,
    };

    // Judge inference (shared with the synchronous /v1/judge endpoint), run with its hold:
    // committed, or released if the judge produced nothing.
    let (st, q, a) = (state.clone(), question.clone(), answer.clone());
    let call = async move { execute_judge(&st, tenant, &q, &a).await.ok_or(()) };
    let Ok(run) = hold.run(call, |r| r.cost).await else {
        return;
    };

    // Persist the judge's own inference_calls row (the judge IS inference).
    let judge_call = InferenceCall {
        id: Uuid::new_v4(),
        session_id: None,
        project_id: None,
        subject_id: Some(node),
        tier: Some("judge".to_string()),
        capability: Capability::TextChat,
        chain_id: Some(state.judge_chain.clone()),
        adapter: run.adapter.clone(),
        model: run.model.clone(),
        api_model_id: run.api_model_id.clone(),
        input_tokens: run.input_tokens,
        output_tokens: run.output_tokens,
        cost_usd: run.cost,
        cost_estimated: None, // §D LN-4: execute_judge reports the actual cost, not the pre-call estimate
        duration_ms: run.duration_ms,
        status: if run.success {
            CallStatus::Success
        } else {
            CallStatus::Failed
        },
        error_type: None,
        fallback_sequence: run.attempts,
        recorded_at: chrono::Utc::now(),
        run_id: None,
        // gateway v0.17.0: torii builds this ledger row itself, as before; credential
        // source, caller attribution and hold settlement are not carried yet; the cost basis is.
        credential_source: None,
        caller_id: None,
        cost_basis: run.cost_basis,
        charged_usd_micros: None,
        reservations: Vec::new(),
    };
    let store = PgGatewayStore {
        pool: state.pool.clone(),
        tenant_id: tenant,
    };
    let _ = store.insert_inference_call(&judge_call).await;

    // Record the judge_score signal on the JUDGED call.
    match run.score {
        Some(s) => {
            let meta = serde_json::json!({
                "judge_model": judge_call.model,
                "judge_call_id": judge_call.id,
                "raw": run.raw.chars().take(120).collect::<String>(),
            });
            let _ = sqlx::query(
                "insert into metering.quality_signals \
                   (tenant_id, id, subject_type, inference_call_id, signal_key, signal_class, \
                    value_num, value_json, unit, source, actor_id, schema_version) \
                 values ($1, gen_random_uuid(), 'call', $2, 'judge_score', 'implicit', \
                         $3::numeric, $4::jsonb, 'score', 'judge', $5, 1)",
            )
            .bind(tenant)
            .bind(judged_call_id)
            .bind(s)
            .bind(meta.to_string())
            .bind(node)
            .execute(&state.pool)
            .await;
        }
        None => tracing::warn!(
            "judge: unparseable score from {:?}",
            run.raw.chars().take(60).collect::<String>()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway::types::config::{ChainEntry, Plane};

    fn chain(id: &str, cap: Capability) -> FallbackChainConfig {
        FallbackChainConfig {
            id: id.into(),
            capability: cap,
            models: vec![ChainEntry {
                model: "claude-sonnet-4-5".into(),
                router: Some("anthropic".into()),
                api_model_id: None,
                priority: 1,
                plane: Plane::Cloud,
            }],
            fallback_triggers: Vec::new(),
        }
    }

    // The judge chain is operator config (TORII_JUDGE_CHAIN): a name the catalog lacks, or a
    // chain that is not a chat chain, must be reported at boot, naming the chain.
    #[test]
    fn a_missing_judge_chain_is_reported_by_name() {
        let err = check_judge_chain("judge-hosted", None).unwrap_err();
        assert!(err.contains("judge-hosted"), "{err}");
    }

    #[test]
    fn a_non_chat_judge_chain_is_refused() {
        let c = chain("embedding", Capability::TextEmbed);
        let err = check_judge_chain("embedding", Some(&c)).unwrap_err();
        assert!(err.contains("chat"), "{err}");
    }

    #[test]
    fn a_chat_judge_chain_is_ready() {
        let c = chain("judge", Capability::TextChat);
        assert!(check_judge_chain("judge", Some(&c)).is_ok());
    }

    // The judge runs on the configured chain, not a fixed `judge` name.
    #[test]
    fn the_judge_runs_on_the_configured_chain() {
        let req = judge_request("judge-hosted", "q?", "a.");
        assert_eq!(req.chain.as_deref(), Some("judge-hosted"));
        assert_eq!(req.capability, Capability::TextChat);
    }
}

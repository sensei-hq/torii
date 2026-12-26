//! AG-16 (#51): the one HTTP runtime API — submit a run as the caller, watch
//! its events, cancel it, and answer its HITL pauses, all authorized.
//!
//! Wiring is shared with the CLI by construction: every handler builds its
//! scheduler through `torii_core::scheduler_boot::build_scheduler` (the same
//! assembly `boot::heavy` drives), with the caller resolved to a `Principal`
//! (`torii_core::identity::resolve_operator_principal`) as both the journaled
//! issuer and the authorizer's identity — #47's identity model over HTTP.
//! Submit charges the caller's budget headroom exactly like `run submit`
//! (`RunCharges::admit` → priced-graph refusal → drive → settle), so a run
//! submitted here and one submitted from the CLI are the same object.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use uuid::Uuid;

use orchestrator::Scheduler;
use orchestrator_core::{
    ConfigSource as _, ConfigStore, Graph, MoneyBudget, NodeId, OrchestratorError, Principal,
    RunBudget, RunId, SchedulerStore, TokenBudget,
};
use torii_core::run_budget::{ChargeError, RunCharges};
use torii_core::scheduler_boot::{SchedulerBoot, SchedulerBootOpts, SchedulerStores};

use crate::auth::Claims;
use crate::capabilities::check_claims_version;
use crate::state::SharedState;

type BootResult = Result<SchedulerBoot, Box<Response>>;

fn err(status: StatusCode, msg: &str) -> Response {
    (status, msg.to_string()).into_response()
}

/// The caller as (tenant, actor, journaled principal): tenant claim present,
/// token fresh, and the subject a member of that tenant (the membership row
/// is what `resolve_operator_principal` checks — a non-member is refused here,
/// never journaled as an issuer).
async fn caller_principal(
    state: &SharedState,
    claims: &Claims,
) -> Result<(Uuid, Uuid, Principal), Box<Response>> {
    let tenant = claims
        .tenant_id
        .ok_or_else(|| Box::new(err(StatusCode::FORBIDDEN, "no active tenant")))?;
    let actor = Uuid::parse_str(&claims.sub)
        .map_err(|_| Box::new(err(StatusCode::UNAUTHORIZED, "bad subject")))?;
    check_claims_version(&state.pool, claims)
        .await
        .map_err(|_| {
            Box::new(err(
                StatusCode::UNAUTHORIZED,
                "stale token — re-authenticate",
            ))
        })?;
    let principal =
        torii_core::identity::resolve_operator_principal(&state.pool, tenant, &claims.sub)
            .await
            .map_err(|e| {
                Box::new(err(
                    StatusCode::FORBIDDEN,
                    &format!("caller is not a member of this tenant: {e}"),
                ))
            })?;
    Ok((tenant, actor, principal))
}

/// Build this tenant's scheduler as `principal` (issuer + authorizer identity).
/// Per-request by design in v1: the issuer is baked into the executor, and a
/// build is a catalog read + facade construction — caching the template is a
/// measured follow-up, not a correctness one. The run-event stream is drained
/// to the log (the CLI's `log_run_events` consumer) so the bounded sink never
/// backs up behind a drive.
async fn boot_for(state: &SharedState, tenant: Uuid, principal: Principal) -> BootResult {
    let fence = std::env::var("TORII_FENCE_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            tracing::error!("TORII_FENCE_VERSION is unset; refusing to boot a run scheduler");
            Box::new(err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "run API is not configured (TORII_FENCE_VERSION unset)",
            ))
        })?;
    let stores = torii_core::TenantStores::open(&state.pool, tenant);
    let gw_config = torii_core::load_gateway_config(&state.pool)
        .await
        .map_err(|e| {
            tracing::error!("agents boot: load gateway config: {e}");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway config unavailable",
            )
        })?;
    let mut boot = torii_core::scheduler_boot::build_scheduler(
        SchedulerStores {
            scheduler_store: Arc::new(stores.scheduler),
            journal: Arc::new(stores.journal),
            content: Arc::new(stores.content),
            context: Arc::new(stores.context),
            config_source: Arc::new(stores.config),
        },
        gw_config,
        SchedulerBootOpts {
            fence,
            issuer: Some(principal),
            authorizer: Some(Arc::new(torii_core::identity::CoreAuthorizer::new(
                state.pool.clone(),
            ))),
            metering: Some(Arc::new(torii_core::metering::PgGatewayStore {
                pool: state.pool.clone(),
                tenant_id: tenant,
            })),
            ..Default::default()
        },
    )
    .await
    .map_err(|e| {
        tracing::error!("agents boot: build scheduler: {e}");
        Box::new(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scheduler unavailable",
        ))
    })?;
    let mut events = boot.events.take().expect("events not yet taken");
    tokio::spawn(async move {
        while let Some(e) = events.recv().await {
            match serde_json::to_string(&e) {
                Ok(j) => tracing::info!(target: "torii::run_event", event = %j, "run event"),
                Err(err) => tracing::warn!(run = %e.run, "run event not serializable: {err}"),
            }
        }
    });
    Ok(boot)
}

#[derive(Deserialize)]
pub struct SubmitRun {
    /// Caller-chosen run id (the CLI's `--run-id`); generated when absent.
    pub run_id: Option<Uuid>,
    pub graph: Graph,
    pub budget_tokens: Option<u64>,
    pub budget_usd: Option<f64>,
}

fn outcome_json(run: RunId, out: &orchestrator::RunOutcome) -> JsonValue {
    let status = if out.paused.is_some() {
        "paused"
    } else if out.failed.is_some() {
        "failed"
    } else {
        "completed"
    };
    json!({
        "run_id": run.0,
        "status": status,
        "completed": out.completed.iter().map(|n| n.0.clone()).collect::<Vec<_>>(),
        "skipped": out.skipped.iter().map(|n| n.0.clone()).collect::<Vec<_>>(),
        "failed": out.failed.as_ref().map(|(node, error)| json!({ "node": node.0, "error": error })),
        "paused": out.paused.as_ref().map(|p| json!({ "node": p.node.0, "reason": p.reason })),
        "outputs": out.outputs.iter().map(|(n, v)| (n.0.clone(), v.clone())).collect::<HashMap<_, _>>(),
    })
}

fn charge_status(e: &ChargeError) -> StatusCode {
    match e {
        ChargeError::OverHeadroom { .. }
        | ChargeError::NoHeadroom { .. }
        | ChargeError::NoBudgetNode => StatusCode::FORBIDDEN,
        ChargeError::AlreadyScheduled(_) => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// `POST /v1/agents/run` — submit `graph` as the caller and drive it inline
/// until it pauses or ends (the CLI `run submit` over HTTP). Charged to the
/// caller's headroom: admit → priced-graph refusal → drive → settle, with the
/// charge abandoned on any pre-drive refusal so headroom is never leaked.
pub async fn submit_run(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<SubmitRun>,
) -> Response {
    let (tenant, _actor, principal) = match caller_principal(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let boot = match boot_for(&state, tenant, principal).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let run = RunId(body.run_id.unwrap_or_else(Uuid::new_v4));
    let scheduler: &Scheduler = &boot.scheduler;

    // Duplicate id: reported as taken BEFORE anything is charged (CLI parity).
    match scheduler.status(run).await {
        Ok(Some(existing)) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "run_id": run.0,
                    "status": existing.status.as_str(),
                    "detail": format!("run {} was already submitted", run.0),
                })),
            )
                .into_response()
        }
        Ok(None) => {}
        Err(e) => {
            tracing::error!("agents submit: status read: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "status read failed");
        }
    }

    let charges = RunCharges::new(state.pool.clone(), tenant);
    let issuer_node = match charges.resolve_issuer(&claims.sub).await {
        Ok(u) => u,
        Err(e) => {
            return err(
                charge_status(&e),
                &format!("not submitted: {e}. Nothing was written."),
            )
        }
    };
    let requested = body
        .budget_usd
        .map(|usd| (usd.max(0.0) * 1_000_000.0) as u64);
    let money = match charges.admit(run, issuer_node, requested).await {
        Ok(m) => m,
        Err(e) => {
            let status = charge_status(&e);
            if status == StatusCode::INTERNAL_SERVER_ERROR {
                tracing::error!("agents submit: admit: {e}");
            }
            return err(status, &format!("not submitted: {e}. Nothing was written."));
        }
    };
    let budget = RunBudget {
        tokens: body.budget_tokens.map(|t| TokenBudget { total_tokens: t }),
        money: Some(MoneyBudget {
            total_micro_usd: money.total_micro_usd,
        }),
    };

    // Priced-graph refusal (#55): every chain the graph can use must price, or the
    // run would fail mid-flight as unpriced. Refusal drops the admitted charge.
    let (registry, _gen) = boot.handle.snapshot();
    let unpriced = torii_core::pricing::unpriced_chains(&body.graph, &registry, &boot.pricing);
    if !unpriced.is_empty() {
        if let Err(cleanup) = charges.abandon(run).await {
            tracing::error!("agents submit: abandon after pricing refusal: {cleanup}");
        }
        let list = unpriced
            .iter()
            .map(|u| format!("chain {:?} (used by {})", u.chain, u.used_by.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        return err(
            StatusCode::BAD_REQUEST,
            &format!(
                "not submitted: every model this run can call must declare pricing under a \
                 money cap, and the gateway would refuse these mid-run as unpriced: {list}"
            ),
        );
    }

    let outcome = scheduler.submit_with_budget(run, body.graph, budget).await;
    if outcome.is_err() {
        if let Err(cleanup) = charges.abandon(run).await {
            tracing::error!("agents submit: abandon after failed submit: {cleanup}");
        }
    }
    match outcome {
        Ok(out) => {
            if let Err(e) = charges.settle(&*boot.journal, run).await {
                tracing::warn!(
                    "agents submit: spend not settled yet ({e}); the next worker tick records it"
                );
            }
            (StatusCode::OK, Json(outcome_json(run, &out))).into_response()
        }
        Err(e) => {
            let status = match &e {
                OrchestratorError::InvalidGraph(_) => StatusCode::BAD_REQUEST,
                OrchestratorError::Store(m) if m.contains("already being driven") => {
                    StatusCode::CONFLICT
                }
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            if status == StatusCode::INTERNAL_SERVER_ERROR {
                tracing::error!("agents submit: drive: {e}");
            }
            err(status, &format!("run not submitted: {e}"))
        }
    }
}

fn status_json(row: &orchestrator_core::ScheduledRun) -> JsonValue {
    json!({
        "run_id": row.run.0,
        "status": row.status.as_str(),
        "next_wake_at": row.next_wake,
        "reason": row.reason,
        "updated_at": row.updated_at,
    })
}

/// `GET /v1/agents/run/{id}` — the schedule row for one of the caller's runs.
pub async fn get_run(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Path(run_id): Path<Uuid>,
) -> Response {
    let (tenant, _actor, _principal) = match caller_principal(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let stores = torii_core::TenantStores::open(&state.pool, tenant);
    match stores.scheduler.status(RunId(run_id)).await {
        Ok(Some(row)) => (StatusCode::OK, Json(status_json(&row))).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such run"),
        Err(e) => {
            tracing::error!("agents status: {e}");
            err(StatusCode::INTERNAL_SERVER_ERROR, "status read failed")
        }
    }
}

#[derive(Deserialize)]
pub struct EventsQuery {
    /// Resume cursor: only events with `seq > after` are streamed. The
    /// `Last-Event-ID` header (the SSE `id:` we emit) takes precedence.
    pub after: Option<u64>,
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled")
}

/// `GET /v1/agents/run/{id}/events?after=N` — journal tail as Server-Sent
/// Events. Each frame's `id:` is the journal seq (resume with `?after=` or
/// the `Last-Event-ID` header); the stream closes once the run is terminal
/// and its tail is drained. Poll-backed over the durable journal — the same
/// events `torii run events` reads, live.
pub async fn run_events(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Path(run_id): Path<Uuid>,
    Query(q): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let (tenant, _actor, _principal) = match caller_principal(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let run = RunId(run_id);
    let stores = torii_core::TenantStores::open(&state.pool, tenant);
    match stores.scheduler.status(run).await {
        Ok(Some(_)) => {}
        Ok(None) => return err(StatusCode::NOT_FOUND, "no such run"),
        Err(e) => {
            tracing::error!("agents events: status read: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "status read failed");
        }
    }
    let mut after: u64 = q.after.unwrap_or(0);
    if let Some(v) = headers.get("last-event-id") {
        if let Ok(v) = v.to_str() {
            if let Ok(parsed) = v.trim().parse::<u64>() {
                after = parsed;
            }
        }
    }
    let journal: Arc<dyn orchestrator_core::ExecutionJournal> = Arc::new(stores.journal);
    let scheduler_store: Arc<dyn SchedulerStore> = Arc::new(stores.scheduler);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, std::convert::Infallible>>(64);
    tokio::spawn(async move {
        loop {
            match journal.load_since(run, after).await {
                Ok(events) => {
                    for (seq, event) in &events {
                        after = *seq;
                        let data = serde_json::to_string(event).unwrap_or_else(|_| "{}".into());
                        if tx
                            .send(Ok(Event::default().id(seq.to_string()).data(data)))
                            .await
                            .is_err()
                        {
                            return; // client gone
                        }
                    }
                    match scheduler_store.status(run).await {
                        Ok(Some(row)) if is_terminal(row.status.as_str()) && events.is_empty() => {
                            break
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                Err(e) => {
                    let _ = tx
                        .send(Ok(Event::default()
                            .event("error")
                            .data(format!("journal read failed: {e}"))))
                        .await;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// `POST /v1/agents/run/{id}/cancel` — cancel the run and settle its charge
/// (the CLI `run cancel` over HTTP). A fault settling is reported in the body,
/// never as failure: the cancellation is already durable.
pub async fn cancel_run(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Path(run_id): Path<Uuid>,
) -> Response {
    let (tenant, _actor, principal) = match caller_principal(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let run = RunId(run_id);
    let boot = match boot_for(&state, tenant, principal).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let before = match boot.scheduler.status(run).await {
        Ok(Some(row)) => row,
        Ok(None) => return err(StatusCode::NOT_FOUND, "no such run"),
        Err(e) => {
            tracing::error!("agents cancel: status read: {e}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "status read failed");
        }
    };
    if is_terminal(before.status.as_str()) {
        return err(
            StatusCode::CONFLICT,
            &format!("not cancelled: run is already {}", before.status.as_str()),
        );
    }
    if let Err(e) = boot.scheduler.cancel(run).await {
        tracing::error!("agents cancel: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "cancel failed");
    }
    let after = boot.scheduler.status(run).await.ok().flatten();
    match after {
        Some(row) if row.status.as_str() == "cancelled" => {
            let charges = RunCharges::new(state.pool.clone(), tenant);
            let settled_note = match charges.settle(&*boot.journal, run).await {
                Ok(_) => json!({ "settled": true }),
                Err(e) => json!({ "settled": false, "settle_error": e.to_string() }),
            };
            let mut body = status_json(&row);
            body.as_object_mut()
                .expect("status object")
                .extend(settled_note.as_object().expect("note object").clone());
            (StatusCode::OK, Json(body)).into_response()
        }
        Some(row) => err(
            StatusCode::CONFLICT,
            &format!("not cancelled: run is already {}", row.status.as_str()),
        ),
        None => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("run {} vanished mid-cancel", before.run.0),
        ),
    }
}

fn answer_status(e: &OrchestratorError) -> StatusCode {
    match e {
        OrchestratorError::NotAuthorized { .. } => StatusCode::FORBIDDEN,
        OrchestratorError::InvalidGraph(_) | OrchestratorError::VersionFenceMismatch { .. } => {
            StatusCode::CONFLICT
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// One HITL answer, journaled through the engine's authorized answer APIs.
enum Answer {
    Gate {
        node: NodeId,
        option: String,
        note: Option<String>,
    },
    Signal {
        node: NodeId,
        payload: JsonValue,
    },
    Agent {
        node: NodeId,
        text: String,
    },
}

/// Shared HITL answer path: load the run's graph, journal the authorized
/// answer through the engine (`Executor::answer_*`, which refuses before any
/// append when the caller is neither approver nor issuer), force-wake, then
/// tick this tenant's scheduler so the run resumes in-process rather than
/// waiting for a worker. Returns the post-tick status row.
async fn answer_and_drive(
    state: &SharedState,
    tenant: Uuid,
    principal: Principal,
    run: RunId,
    answer: Answer,
) -> Response {
    let boot = match boot_for(state, tenant, principal.clone()).await {
        Ok(b) => b,
        Err(resp) => return *resp,
    };
    let graph = match torii_core::scheduler_boot::load_run_graph(&state.pool, tenant, run).await {
        Some(g) => g,
        None => return err(StatusCode::NOT_FOUND, "no such run"),
    };
    let result = match answer {
        Answer::Gate { node, option, note } => {
            boot.executor
                .answer_gate(run, &graph, &node, &option, note, principal)
                .await
        }
        Answer::Signal { node, payload } => {
            boot.executor
                .answer_signal(run, &graph, &node, payload, principal)
                .await
        }
        Answer::Agent { node, text } => {
            boot.executor
                .answer_agent(run, &graph, &node, text, principal)
                .await
        }
    };
    let seq = match result {
        Ok(seq) => seq,
        Err(e) => {
            let status = answer_status(&e);
            if status == StatusCode::INTERNAL_SERVER_ERROR {
                tracing::error!("agents answer: {e}");
            }
            return err(status, &format!("not delivered: {e}"));
        }
    };
    if let Err(e) = boot.scheduler.force_wake(run).await {
        tracing::warn!("agents answer: force_wake {}: {e}", run.0);
    }
    match boot.scheduler.tick().await {
        Ok(n) => tracing::debug!("agents answer: tick drove {n} run(s)"),
        Err(e) => tracing::warn!("agents answer: tick after wake: {e}"),
    }
    let row = boot.scheduler.status(run).await.ok().flatten();
    match row {
        Some(row) => {
            let mut body = status_json(&row);
            body["journal_seq"] = json!(seq);
            (StatusCode::OK, Json(body)).into_response()
        }
        None => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "run vanished after answer",
        ),
    }
}

#[derive(Deserialize)]
pub struct DecideRun {
    pub node: String,
    pub option: String,
    pub note: Option<String>,
}

/// `POST /v1/agents/run/{id}/decide` — answer a HumanGate pause by menu option.
pub async fn decide_run(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Path(run_id): Path<Uuid>,
    Json(body): Json<DecideRun>,
) -> Response {
    let (tenant, _actor, principal) = match caller_principal(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    answer_and_drive(
        &state,
        tenant,
        principal,
        RunId(run_id),
        Answer::Gate {
            node: NodeId(body.node),
            option: body.option,
            note: body.note,
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct SignalRun {
    pub node: String,
    pub payload: JsonValue,
}

/// `POST /v1/agents/run/{id}/signal` — deliver a signal to an AwaitSignal node.
pub async fn signal_run(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Path(run_id): Path<Uuid>,
    Json(body): Json<SignalRun>,
) -> Response {
    let (tenant, _actor, principal) = match caller_principal(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    answer_and_drive(
        &state,
        tenant,
        principal,
        RunId(run_id),
        Answer::Signal {
            node: NodeId(body.node),
            payload: body.payload,
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct AnswerRun {
    pub node: String,
    pub text: String,
}

/// `POST /v1/agents/run/{id}/answer` — answer a human-backed Agent node with free text.
pub async fn answer_run(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Path(run_id): Path<Uuid>,
    Json(body): Json<AnswerRun>,
) -> Response {
    let (tenant, _actor, principal) = match caller_principal(&state, &claims).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    answer_and_drive(
        &state,
        tenant,
        principal,
        RunId(run_id),
        Answer::Agent {
            node: NodeId(body.node),
            text: body.text,
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct PublishRegistry {
    /// Registry files by relative path (`agents/*.md`, `skills/*.md`, …) — the
    /// same layout `torii config push <dir>` reads from disk.
    pub files: HashMap<String, String>,
}

/// `POST /rpc/registry/publish` — publish a registry (AG-6/AG-14 over HTTP):
/// capability `chain.write`; validates by loading through the same
/// `FilesystemConfigSource` the CLI push uses, then stores + bumps the
/// tenant's config generation. Path traversal in file names is refused.
pub async fn publish_registry(
    Extension(claims): Extension<Claims>,
    State(state): State<SharedState>,
    Json(body): Json<PublishRegistry>,
) -> Response {
    let (tenant, _actor) = match crate::routes::rpc::authorize(&state, &claims, "chain.write").await
    {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    if body.files.is_empty() {
        return err(StatusCode::BAD_REQUEST, "no files to publish");
    }
    let dir = std::env::temp_dir().join(format!("torii-publish-{}", Uuid::new_v4()));
    let write_result = (|| -> Result<(), String> {
        for (rel, content) in &body.files {
            let path = std::path::Path::new(rel);
            if path.is_absolute()
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!("refusing unsafe registry path: {rel}"));
            }
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&full, content).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_dir_all(&dir);
        return err(StatusCode::BAD_REQUEST, &e);
    }
    let load = orchestrator_store::FilesystemConfigSource::new(dir.clone())
        .load()
        .await;
    let stores = torii_core::TenantStores::open(&state.pool, tenant);
    let result = match load {
        Ok(cfg) => stores.config.store_and_bump(&cfg).await,
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_dir_all(&dir);
    match result {
        Ok(version) => (StatusCode::OK, Json(json!({ "config_version": version }))).into_response(),
        Err(e) => {
            tracing::warn!("registry publish refused: {e}");
            err(StatusCode::BAD_REQUEST, &format!("registry refused: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Extension, State};
    use sqlx::PgPool;

    async fn pool() -> PgPool {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://postgres:postgres@127.0.0.1:55322/postgres".into());
        PgPool::connect(&url)
            .await
            .expect("connect local Supabase (55322)")
    }

    fn db_state(pool: PgPool) -> SharedState {
        use gateway::adapters::AdapterRegistry;
        use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
        let gateway = Arc::new(gateway::Gateway::new(
            Default::default(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        ));
        crate::state::test_state(
            pool,
            gateway,
            crate::keys::TenantRouterPolicy::default(),
            crate::state::TenantKeyCache::new(None),
            false,
        )
    }

    /// DB-current claims: fresh claims_version (org creation bumps it) + the
    /// profile's role ids (capability/principal resolution reads the JWT).
    async fn fresh_claims(pool: &PgPool, sub: Uuid, tenant: Uuid) -> Claims {
        let claims_version: i64 =
            sqlx::query_scalar("select claims_version from core.profiles where id = $1")
                .bind(sub)
                .fetch_one(pool)
                .await
                .unwrap();
        let role_ids: Vec<Uuid> = sqlx::query_scalar(
            "select role_id from core.profile_roles where tenant_id = $1 and profile_id = $2",
        )
        .bind(tenant)
        .bind(sub)
        .fetch_all(pool)
        .await
        .unwrap();
        Claims {
            sub: sub.to_string(),
            tenant_id: Some(tenant),
            role_ids,
            claims_version,
            role: Some("authenticated".into()),
            exp: usize::MAX,
            aud: None,
        }
    }

    /// A self-serve org whose root budget cap is raised so `RunCharges::admit`
    /// has headroom (the seeded default is $0 — fail-closed by design).
    async fn create_org_with_cap(state: &SharedState, actor: Uuid) -> Uuid {
        use axum::Json as AxJson;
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
            AxJson(crate::routes::rpc::CreateOrg {
                name: format!("Agents Org {actor}"),
            }),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let tenant: Uuid =
            sqlx::query_scalar("select tenant_id from core.memberships where profile_id = $1")
                .bind(actor)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        sqlx::query(
            "update governance.nodes set cap_amount = 100, enforcement = 'hard' \
             where tenant_id = $1 and org_unit_id in \
               (select id from core.org_units where tenant_id = $1 and parent_id is null)",
        )
        .bind(tenant)
        .execute(&state.pool)
        .await
        .unwrap();
        tenant
    }

    async fn drop_org(pool: &PgPool, tenant: Uuid, actor: Uuid) {
        let mut tx = pool.begin().await.unwrap();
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
        sqlx::query("delete from core.profiles where id=$1")
            .bind(actor)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("delete from core.tenants where id=$1")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    fn gate_graph(approvers: Option<Vec<Principal>>) -> Graph {
        use orchestrator_core::{GateOption, GateOutcome, Node, NodeKind};
        Graph {
            nodes: vec![Node {
                id: NodeId("gate".into()),
                kind: NodeKind::HumanGate {
                    options: vec![GateOption {
                        name: "ship".into(),
                        outcome: GateOutcome::Complete,
                    }],
                    timeout: None,
                    approvers,
                },
                deps: vec![],
            }],
        }
    }

    async fn body_json(resp: Response) -> (StatusCode, JsonValue) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null);
        (status, value)
    }

    /// AG-16 done-when: a run submitted over HTTP pauses on its gate; a
    /// non-issuer member's decision is refused (403, nothing journaled); the
    /// issuer's decision resumes it to completion; events stream the journal.
    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn submit_pauses_decide_refuses_stranger_then_completes() {
        use orchestrator_core::ExecutionJournal as _;
        std::env::set_var("TORII_FENCE_VERSION", "test-fence");
        let pool = pool().await;
        let state = db_state(pool.clone());
        let owner = Uuid::new_v4();
        let tenant = create_org_with_cap(&state, owner).await;
        let owner_claims = fresh_claims(&pool, owner, tenant).await;

        // A second member: in the tenant, but neither issuer nor approver.
        let stranger = Uuid::new_v4();
        sqlx::query("insert into core.profiles (id) values ($1)")
            .bind(stranger)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into core.memberships (profile_id, tenant_id, assigned_by) \
             values ($1, $2, 'test')",
        )
        .bind(stranger)
        .bind(tenant)
        .execute(&pool)
        .await
        .unwrap();
        let stranger_claims = fresh_claims(&pool, stranger, tenant).await;

        // Approver list = the owner's resolved principal (#47 identity shape);
        // the stranger is neither on it nor the issuer → refused.
        let owner_principal =
            torii_core::identity::resolve_operator_principal(&pool, tenant, &owner.to_string())
                .await
                .unwrap();
        let run_id = Uuid::new_v4();
        let resp = submit_run(
            Extension(owner_claims.clone()),
            State(state.clone()),
            Json(SubmitRun {
                run_id: Some(run_id),
                graph: gate_graph(Some(vec![owner_principal])),
                budget_tokens: None,
                budget_usd: Some(1.0),
            }),
        )
        .await;
        let (status, body) = body_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "paused", "{body}");
        assert_eq!(body["paused"]["node"], "gate", "{body}");

        // Stranger decides → 403, and the journal holds no GateDecided.
        let resp = decide_run(
            Extension(stranger_claims),
            State(state.clone()),
            Path(run_id),
            Json(DecideRun {
                node: "gate".into(),
                option: "ship".into(),
                note: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let stores = torii_core::TenantStores::open(&pool, tenant);
        let events = stores.journal.load(RunId(run_id)).await.unwrap();
        assert!(
            !events
                .iter()
                .any(|(_, e)| matches!(e, orchestrator_core::JournalEvent::GateDecided { .. })),
            "a refused decision journals nothing"
        );

        // Issuer decides → journaled + driven to completion in the same call.
        let resp = decide_run(
            Extension(owner_claims.clone()),
            State(state.clone()),
            Path(run_id),
            Json(DecideRun {
                node: "gate".into(),
                option: "ship".into(),
                note: Some("looks good".into()),
            }),
        )
        .await;
        let (status, body) = body_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "completed", "{body}");

        // Status read + SSE tail over the same journal.
        let resp = get_run(
            Extension(owner_claims.clone()),
            State(state.clone()),
            Path(run_id),
        )
        .await;
        let (status, body) = body_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "completed", "{body}");

        let resp = run_events(
            Extension(owner_claims),
            State(state.clone()),
            Path(run_id),
            Query(EventsQuery { after: Some(0) }),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = tokio::time::timeout(
            Duration::from_secs(10),
            axum::body::to_bytes(resp.into_body(), 4 << 20),
        )
        .await
        .expect("events stream closes at terminal")
        .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("GateDecided"),
            "stream carries the decision: {text}"
        );
        assert!(
            text.contains("RunCompleted"),
            "stream carries completion: {text}"
        );

        let _ = sqlx::query("delete from core.memberships where profile_id = $1")
            .bind(stranger)
            .execute(&pool)
            .await;
        let _ = sqlx::query("delete from core.profiles where id = $1")
            .bind(stranger)
            .execute(&pool)
            .await;
        drop_org(&pool, tenant, owner).await;
    }

    /// Cancel settles: a paused run cancels over HTTP; a second cancel is 409.
    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn cancel_paused_run_then_conflict() {
        std::env::set_var("TORII_FENCE_VERSION", "test-fence");
        let pool = pool().await;
        let state = db_state(pool.clone());
        let owner = Uuid::new_v4();
        let tenant = create_org_with_cap(&state, owner).await;
        let claims = fresh_claims(&pool, owner, tenant).await;
        let run_id = Uuid::new_v4();
        let resp = submit_run(
            Extension(claims.clone()),
            State(state.clone()),
            Json(SubmitRun {
                run_id: Some(run_id),
                graph: gate_graph(None),
                budget_tokens: None,
                budget_usd: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = cancel_run(
            Extension(claims.clone()),
            State(state.clone()),
            Path(run_id),
        )
        .await;
        let (status, body) = body_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "cancelled", "{body}");

        let resp = cancel_run(Extension(claims), State(state.clone()), Path(run_id)).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        drop_org(&pool, tenant, owner).await;
    }

    /// Registry publish: traversal refused; a valid agent file publishes and
    /// bumps the tenant's config version.
    #[tokio::test]
    #[ignore = "requires local Supabase (55322)"]
    async fn publish_registry_guards_traversal_and_bumps() {
        let pool = pool().await;
        let state = db_state(pool.clone());
        let owner = Uuid::new_v4();
        let tenant = create_org_with_cap(&state, owner).await;
        let claims = fresh_claims(&pool, owner, tenant).await;

        let resp = publish_registry(
            Extension(claims.clone()),
            State(state.clone()),
            Json(PublishRegistry {
                files: [("../evil.md".into(), "x".into())].into_iter().collect(),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let agent = include_str!("../../../../crates/core/defaults/agents/planner.md");
        let resp = publish_registry(
            Extension(claims),
            State(state.clone()),
            Json(PublishRegistry {
                files: [("agents/planner.md".into(), agent.into())]
                    .into_iter()
                    .collect(),
            }),
        )
        .await;
        let (status, body) = body_json(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["config_version"].as_u64().unwrap_or(0) >= 1, "{body}");

        drop_org(&pool, tenant, owner).await;
    }
}

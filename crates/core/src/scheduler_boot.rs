//! Scheduler construction — the one place an `Executor` + `Scheduler` are wired
//! over injected stores for BOTH drivers (AG-16 #51): the CLI's `boot::heavy`
//! (operator submit + `worker serve`) and the gateway service's HTTP run API.
//!
//! Everything env-shaped (fence version, wake/drive policies, planner-selector
//! choice, issuer resolution) arrives as [`SchedulerBootOpts`]; everything
//! tenant-shaped arrives as [`SchedulerStores`]. The CLI keeps its env parsing
//! and registry validation; this module owns the executor assembly itself —
//! facade build, adapter check, hooks, tools, reconcilers, sandbox — exactly
//! as `boot::heavy` built it inline before the extraction.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gateway::store::GatewayStore;
use gateway::types::config::GatewayConfig;
use gateway::FacadeBuilder;
use orchestrator::agent::tools::{
    FsReadTool, FsWriteReconciler, FsWriteTool, ReconcileRegistry, ShellTool, ToolRegistry,
};
use orchestrator::{Executor, Scheduler, WakeRetryPolicy};
use orchestrator_core::{
    Authorizer, Clock, ConfigSource, ContentStore, ContextStore, ExecutionJournal,
    OrchestratorError, PatternRedactor, PlannerSelector, Principal, RegistryHandle,
    RulePlannerSelector, RunId, SchedulerStore, SystemClock,
};
use serde_json::Value as JsonValue;
use uuid::Uuid;

use crate::events::{RunEventSink, RunEvents, DEFAULT_EVENT_BUFFER};

/// The store set a scheduler drives over — already-opened, tenant-scoped.
pub struct SchedulerStores {
    pub scheduler_store: Arc<dyn SchedulerStore>,
    pub journal: Arc<dyn ExecutionJournal>,
    pub content: Arc<dyn ContentStore>,
    pub context: Arc<dyn ContextStore>,
    pub config_source: Arc<dyn ConfigSource>,
}

/// The tunables of one executor build. `Default` is torii's shipped policy
/// (the CLI's env overrides land here from `boot`); the gateway passes the same
/// defaults with a per-caller issuer/authorizer.
pub struct SchedulerBootOpts {
    /// The config fence every run is stamped with (`TORII_FENCE_VERSION` on the CLI).
    pub fence: String,
    /// The journaled issuer stamped on runs this executor submits.
    pub issuer: Option<Principal>,
    /// The #47 answer authorizer (`CoreAuthorizer` on Postgres; unwired on memory).
    pub authorizer: Option<Arc<dyn Authorizer>>,
    /// Planner selector; `None` wires the pure `RulePlannerSelector` (the torii default).
    pub planner_selector: Option<Arc<dyn PlannerSelector>>,
    /// A registry handle the caller already loaded + validated (the CLI boot path);
    /// `None` loads one from `config_source`.
    pub preloaded_handle: Option<RegistryHandle>,
    /// Metering store behind the facade gateway; `None` records nothing.
    pub metering: Option<Arc<dyn GatewayStore>>,
    /// Workspace root enabling `fs_write`/`shell` tools + the platform sandbox.
    pub workspace_root: Option<PathBuf>,
    pub wake_retry: WakeRetryPolicy,
    pub wake_lease: chrono::Duration,
    pub map_concurrency: usize,
    pub transient_attempts: u32,
}

impl Default for SchedulerBootOpts {
    fn default() -> Self {
        Self {
            fence: String::new(),
            issuer: None,
            authorizer: None,
            planner_selector: None,
            preloaded_handle: None,
            metering: None,
            workspace_root: None,
            wake_retry: WakeRetryPolicy::default(),
            wake_lease: chrono::Duration::seconds(60),
            map_concurrency: 8,
            transient_attempts: 3,
        }
    }
}

/// What a build produces: the driver, a clone of its executor (for the
/// authorized answer APIs), the pinned registry handle, the gateway's chains
/// and pricing slice, the run-event stream, and the clock the wake loops use.
pub struct SchedulerBoot {
    pub scheduler: Scheduler,
    pub executor: Executor,
    /// The journal the executor writes — handed back so callers can fold it
    /// (charge settlement, status reads) without reopening the stores.
    pub journal: Arc<dyn ExecutionJournal>,
    pub handle: RegistryHandle,
    pub chains: HashMap<String, gateway::types::config::FallbackChainConfig>,
    pub pricing: GatewayConfig,
    /// `Some` until a consumer takes it (the gateway drains it to the log;
    /// the CLI hands it to `HeavyDeps`).
    pub events: Option<RunEvents>,
    pub clock: Arc<dyn Clock>,
}

/// Refuse a gateway config that registered no working adapter (the CLI's
/// `require_adapters`, generalized): `FacadeBuilder::build` is infallible and
/// silently skips a router it cannot wire, which would leave a worker
/// terminally failing every run it wakes.
fn require_adapters(
    registered: &[String],
    configured_routers: &[String],
    source: &str,
) -> Result<(), OrchestratorError> {
    if registered.is_empty() {
        let detail = if configured_routers.is_empty() {
            "it has no routers configured at all".to_string()
        } else {
            format!(
                "it configured {} but none produced a working adapter — an unsupported or \
                 not-yet-wired router (e.g. `bedrock`, which requires explicit AWS SDK setup \
                 and is never registered from config alone) is silently skipped, not reported \
                 as an error",
                configured_routers.join(", ")
            )
        };
        return Err(OrchestratorError::InvalidGraph(format!(
            "{source} registered no provider adapters: {detail}. Every model call would \
             fail, and a worker would terminally fail every run it wakes."
        )));
    }
    Ok(())
}

/// Build the executor + scheduler over `stores` from `gw_config` (moved in;
/// its chains/models are cloned back out as the pricing slice).
pub async fn build_scheduler(
    stores: SchedulerStores,
    gw_config: GatewayConfig,
    opts: SchedulerBootOpts,
) -> Result<SchedulerBoot, OrchestratorError> {
    let handle = match opts.preloaded_handle {
        Some(h) => h,
        None => RegistryHandle::from_source(stores.config_source.as_ref()).await?,
    };
    let chains = gw_config.chains.clone();
    let pricing = GatewayConfig {
        chains: gw_config.chains.clone(),
        models: gw_config.models.clone(),
        ..Default::default()
    };
    let configured_routers: Vec<String> = gw_config.routers.keys().cloned().collect();
    let builder = FacadeBuilder::new(gw_config);
    let registered = builder.registry().clone();
    let facade = builder.build().await;
    require_adapters(
        &registered.list().await,
        &configured_routers,
        "gateway config",
    )?;

    // System One §9.2: the executor's calls are ledger rows, not journal state only.
    // A store-less build (the memory backend) records nothing, exactly as before.
    let gateway = match opts.metering.clone() {
        Some(store) => Arc::new(facade.gateway.with_store(store)),
        None => Arc::new(facade.gateway),
    };

    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    // AG-18: hooks on EVERY drive — a drive without hooks that honoured a decision would
    // leave no `DecisionHookFired` marker, so the next hooked drive would report it late.
    let (sink, events) = RunEventSink::bounded(DEFAULT_EVENT_BUFFER);
    let planner_selector = opts
        .planner_selector
        .unwrap_or_else(|| Arc::new(RulePlannerSelector::new(None)) as Arc<dyn PlannerSelector>);
    let mut executor = Executor::new(gateway, stores.journal.clone(), opts.fence)
        .with_hooks(sink)
        .with_concurrency(opts.map_concurrency)
        .with_max_transient_attempts(opts.transient_attempts)
        .with_content_store(stores.content.clone())
        .with_context_store(stores.context.clone())
        .with_registry_handle(handle.clone())
        // A production binary defaults SECURE: the redactor is unconditional, no opt-out.
        .with_redactor(Arc::new(PatternRedactor::default()))
        .with_clock(clock.clone())
        // Built-in tools the config-declared ToolSpecs promise (fs read/write + shell).
        // Safe unconditionally: `fs_read`/`fs_write` refuse loud without a workspace
        // root, and `shell` refuses loud without a wired sandbox (both below).
        .with_tools(Arc::new(
            ToolRegistry::default()
                .with_tool(Arc::new(FsReadTool))
                .with_tool(Arc::new(FsWriteTool))
                .with_tool(Arc::new(ShellTool)),
        ))
        // `fs_write` is idempotent (truncate-and-replace), so its reconciler simply lets
        // a crashed write re-run. `shell` stays absent (not idempotent; parks for a human).
        .with_reconcilers(Arc::new(
            ReconcileRegistry::default().with_provider("fs_write", Arc::new(FsWriteReconciler)),
        ))
        .with_planner_selector(planner_selector);

    // AG-10 (#47): human answers are authorized against core identities; runs this
    // executor submits carry the given issuer. Callers on the memory backend pass
    // neither and stay trust-based, as before the extraction.
    if let Some(authorizer) = opts.authorizer {
        executor = executor.with_authorizer(authorizer);
    }
    if let Some(issuer) = opts.issuer {
        executor = executor.with_issuer(issuer);
    }

    if let Some(root) = opts.workspace_root {
        executor = executor.with_workspace_root(root);
        #[cfg(target_os = "macos")]
        {
            executor = executor.with_sandbox(Arc::new(orchestrator::agent::sandbox::MacosSandbox));
        }
        #[cfg(target_os = "linux")]
        {
            executor = executor.with_sandbox(Arc::new(orchestrator::agent::sandbox::LinuxSandbox));
        }
    }

    let scheduler = Scheduler::new(
        stores.scheduler_store.clone(),
        executor.clone(),
        stores.journal.clone(),
        clock.clone(),
    )
    .with_wake_retry(opts.wake_retry)
    .with_lease(opts.wake_lease);

    Ok(SchedulerBoot {
        scheduler,
        executor,
        journal: stores.journal.clone(),
        handle,
        chains,
        pricing,
        events: Some(events),
        clock,
    })
}

/// AG-10 (#47): a run's persisted graph from the scheduler store — the approver
/// lists the authorized answering verbs check. `None` when the run (or the
/// store row) does not exist.
pub async fn load_run_graph(
    pool: &sqlx::PgPool,
    tenant: Uuid,
    run: RunId,
) -> Option<orchestrator_core::Graph> {
    let row: JsonValue = sqlx::query_scalar(
        "select graph from runs.scheduled_runs where tenant_id = $1 and run_id = $2",
    )
    .bind(tenant)
    .bind(run.0)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;
    serde_json::from_value(row).ok()
}

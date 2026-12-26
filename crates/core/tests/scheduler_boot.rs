//! AG-16 (#51): torii-core owns scheduler construction — the set of stores +
//! gateway config + fence + issuer that `boot::heavy` used to wire inline —
//! so the gateway service builds the identical Scheduler the CLI drives.

use std::sync::Arc;

use gateway_store::{
    InMemoryConfigStore, InMemoryContentStore, InMemoryContextStore, InMemoryJournal,
    InMemorySchedulerStore,
};
use orchestrator_core::{ConfigSource, RunId};
use torii_core::scheduler_boot::{build_scheduler, SchedulerBootOpts, SchedulerStores};

#[tokio::test]
async fn build_scheduler_constructs_over_in_memory_stores() {
    let content = Arc::new(InMemoryContentStore::new());
    let config = Arc::new(InMemoryConfigStore::new());
    let stores = SchedulerStores {
        scheduler_store: Arc::new(InMemorySchedulerStore::new()),
        journal: Arc::new(InMemoryJournal::default()),
        content: content.clone(),
        context: Arc::new(InMemoryContextStore::new(content)),
        config_source: config as Arc<dyn ConfigSource>,
    };

    // One OpenAI-wire router so the facade registers an adapter (build-time only;
    // no network). An empty config is refused by require_adapters, by design.
    let mut config = gateway::types::config::GatewayConfig::default();
    config.routers.insert(
        "fake".into(),
        serde_json::from_value(serde_json::json!({
            "adapter": "openai",
            "url": "http://127.0.0.1:9/v1",
            "models": ["m1"]
        }))
        .expect("router config"),
    );
    config.models.insert(
        "m1".into(),
        serde_json::from_value(serde_json::json!({
            "id": "m1",
            "provider": "fake",
            "capabilities": [],
            "context_window": 8192,
            "max_output_tokens": 1024
        }))
        .expect("model config"),
    );

    let boot = build_scheduler(
        stores,
        config,
        SchedulerBootOpts {
            fence: "test".into(),
            ..Default::default()
        },
    )
    .await
    .expect("scheduler builds over in-memory stores");

    // The built scheduler answers status reads; chains echo the (empty) config.
    let status = boot
        .scheduler
        .status(RunId(uuid::Uuid::new_v4()))
        .await
        .expect("status read");
    assert!(status.is_none(), "unknown run has no schedule row");
    assert!(boot.chains.is_empty());
    assert!(
        boot.pricing.routers.is_empty(),
        "pricing slice drops routers"
    );
    assert!(boot.pricing.models.contains_key("m1"));
}

fn memory_stores() -> SchedulerStores {
    let content = Arc::new(InMemoryContentStore::new());
    SchedulerStores {
        scheduler_store: Arc::new(InMemorySchedulerStore::new()),
        journal: Arc::new(InMemoryJournal::default()),
        content: content.clone(),
        context: Arc::new(InMemoryContextStore::new(content)),
        config_source: Arc::new(InMemoryConfigStore::new()) as Arc<dyn ConfigSource>,
    }
}

/// FIX 1 (moved from cli boot): an empty gateway config registers no adapters and
/// must be refused at build, not fail every run it wakes.
#[tokio::test]
async fn build_refuses_a_config_with_no_routers() {
    let err = match build_scheduler(
        memory_stores(),
        gateway::types::config::GatewayConfig::default(),
        SchedulerBootOpts::default(),
    )
    .await
    {
        Ok(_) => panic!("must refuse"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(msg.contains("no provider adapters"), "{msg}");
    assert!(msg.contains("no routers configured"), "{msg}");
}

/// A config naming only an unwireable router (`bedrock` — deliberately skipped by
/// the facade) must name that router in the refusal.
#[tokio::test]
async fn build_refuses_and_names_an_unwireable_router() {
    let mut config = gateway::types::config::GatewayConfig::default();
    config.routers.insert(
        "bedrock".into(),
        serde_json::from_value(serde_json::json!({ "url": "http://127.0.0.1:9" }))
            .expect("router config"),
    );
    let err = match build_scheduler(memory_stores(), config, SchedulerBootOpts::default()).await {
        Ok(_) => panic!("must refuse"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("bedrock"), "{err}");
}

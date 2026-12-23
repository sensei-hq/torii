//! AC8 — the operator loop, end to end, across a process boundary.
//!
//! `DATABASE_URL`-guarded (a conditional `#[ignore]`, see build.rs): runs against torii's
//! database with its schema applied, each test in a tenant of its own (TM-8c). Absent a
//! database the tests are reported `ignored`, which keeps the default `cargo test` DB-free.
//!
//! Process A submits a graph against a gated gateway and it takes a DURABLE pause. The
//! torii operator commands then observe that pause and act on it. Finally a FRESH set of
//! stores + executor — process B, sharing NOTHING in-process with A — drives it through
//! torii's own `worker serve --once` loop, with zero re-spend of the tokens A already paid
//! for.
//!
//! Every test here drives its process B through the REAL [`torii::cmd::worker::serve`]
//! rather than calling `Scheduler::tick` directly: asserting a re-implementation of the
//! single-tick contract would prove nothing about the command an operator actually runs.
//! That is the reason this crate is a lib+bin pair.
//!
//! SP-6 s1 adds AC7, the HITL counterpart: the pause is not a provider's, it is a
//! GRAPH's — an `AwaitSignal` node designed to wait for a human — and the operator
//! command in the middle carries an ANSWER back in rather than merely resuming.

use chrono::{DateTime, Duration, Utc};
use kernel::types::cost::TokenUsage;
use orchestrator::test_support::{
    CallLog, FakeClock, gated_gateway, metered_gateway, price_single_chain, recording_gateway,
};
use orchestrator::{Executor, Scheduler};
use orchestrator_core::ConfigStore;
use orchestrator_core::{
    ConfigSource, ContextKey, ContextStore, ExecutionJournal, GateOption, GateOutcome, GateSpec,
    Graph, JournalEvent, LoopBody, LoopGateOption, Node, NodeId, NodeKind, RegistryHandle, RunId,
    RunStatus, SchedulerStore, Scope, TokenBudget,
};
use std::sync::Arc;
use torii_core::stores::{
    PgConfigStore, PgContentStore, PgContextStore, PgJournal, PgSchedulerStore,
};

/// **The SECOND layer, since the conditional-ignore gate.** The first is
/// `#[cfg_attr(not(have_database_url), ignore = "...")]` on every test below, driven by
/// this package's `build.rs` — that is what makes a database-less run report these as
/// `ignored` rather than as PASSED, which is what the runtime early-return made them.
/// This helper still runs, and still announces, for the case the cfg cannot see: the
/// variable present at BUILD time and gone at run time.
///
/// WHOLE-SLICE FIX 6: `None` also emits a VISIBLE skip notice naming the test, so a green
/// run that touched no database is distinguishable from one that did. Written to the real
/// stderr rather than through `eprintln!`, which libtest captures for a passing test. (Same
/// helper as torii's internal `test_guard::db_url`; an integration test is a separate crate
/// and cannot see a `#[cfg(test)]` item.)
fn db_url() -> Option<String> {
    let url = std::env::var("DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if url.is_none() {
        use std::io::Write;
        let name = std::thread::current()
            .name()
            .unwrap_or("<unnamed test>")
            .to_string();
        // Formatted first, then ONE `write_all`: `Stderr` is unbuffered, so a
        // `writeln!` emits a separate syscall per format fragment and a parallel
        // test's output interleaves mid-line.
        let line = format!("SKIP {name}: DATABASE_URL not set\n");
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    url
}

/// The test's database AND its own tenant (TM-8c). torii's stores are tenant-scoped, so a
/// tenant of its own isolates a test completely: `tick()` claims only this tenant's due runs,
/// and the registry generation is this tenant's — what the shared `scheduler_guard` /
/// `config_guard` locks used to buy, without serializing the suite. The tenant (and every row
/// it owns) is removed on drop, also when the test panicked.
struct Db {
    url: String,
    tenant: uuid::Uuid,
    pool: sqlx::PgPool,
}

impl Db {
    async fn new() -> Option<Db> {
        let url = db_url()?;
        let tenant = uuid::Uuid::new_v4();
        let pool = torii_core::connect(&url, 4).await.expect("connect");
        sqlx::query(
            "insert into core.tenants (id, name, slug, modified_by) values ($1, $2, $2, 'torii-e2e')",
        )
        .bind(tenant)
        .bind(format!("torii-e2e-{tenant}"))
        .execute(&pool)
        .await
        .expect("create the test tenant");
        Some(Db { url, tenant, pool })
    }

    /// The test's ONE pool (capped at 4). Every "process" still gets its OWN store, journal and
    /// executor instances — which is what "shares nothing in-process" means: none of them holds
    /// state outside the database. (The drive lock detaches its own session from the pool.)
    ///
    /// Not a pool per store: the suite runs in parallel, every pool keeps its connections until
    /// the test ends, and a pool per store peaked at ~85 of Postgres's default 100 connections —
    /// 20 other sessions on the database then failed 7 of 8 tests on pool acquisition.
    async fn pool(&self) -> sqlx::PgPool {
        self.pool.clone()
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let (url, tenant) = (self.url.clone(), self.tenant);
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async move {
                use sqlx::Connection;
                if let Ok(mut c) = sqlx::PgConnection::connect(&url).await {
                    // Its users first (AG-13 issuers): a membership holds the tenant.
                    let _ = sqlx::query(
                        "delete from core.profiles where id in \
                           (select profile_id from core.memberships where tenant_id = $1)",
                    )
                    .bind(tenant)
                    .execute(&mut c)
                    .await;
                    let _ = sqlx::query("delete from core.tenants where id = $1")
                        .bind(tenant)
                        .execute(&mut c)
                        .await;
                }
            });
        })
        .join();
    }
}

/// One `ModelCall` node whose prompt is `marker` — the smallest graph that spends a token.
///
/// The marker is the run's own id, which makes every gateway call attributable to the run
/// that caused it. That matters because a `tick` legitimately drives EVERY due run in the
/// shared table (leftover rows from other suites included), so a bare `calls.len()` would
/// count other runs' spend as this one's.
fn one_node_graph(marker: &str) -> Graph {
    Graph {
        nodes: vec![Node {
            id: NodeId("n1".into()),
            kind: NodeKind::ModelCall {
                chain: "c".into(),
                payload: serde_json::json!({ "prompt": marker }),
            },
            deps: vec![],
        }],
    }
}

/// SP-DATA-5 AC6: a LINEAR TWO-node graph, `n1 → n2`, each node's prompt carrying the
/// run's own marker plus its node id so a call is attributable to both the run AND the
/// node — which is what lets the budget e2e below say "n1 was replayed, n2 was driven"
/// rather than merely "one call happened".
///
/// Two nodes because a budget pause needs a node LEFT to gate: the run must spend past
/// its cap on `n1` and then be refused at `n2`, in that same drive.
fn two_node_graph(marker: &str) -> Graph {
    let node = |id: &str| Node {
        id: NodeId(id.into()),
        kind: NodeKind::ModelCall {
            chain: "c".into(),
            payload: serde_json::json!({ "prompt": format!("{marker}#{id}") }),
        },
        deps: if id == "n1" {
            vec![]
        } else {
            vec![orchestrator_core::Dep::hard("n1")]
        },
    };
    Graph {
        nodes: vec![node("n1"), node("n2")],
    }
}

/// SP-6 s1 AC7: `n1 → gate → n2`, where `gate` is an [`NodeKind::AwaitSignal`] — the
/// smallest graph with all three parts the acceptance criterion names: a PREFIX that
/// costs real tokens (`n1`, paid for by process A), the human gate itself, and a
/// SUCCESSOR that can only run once the gate has read its answer (`n2`).
///
/// Each `ModelCall`'s prompt IS its node id, and every node id is qualified by the run's
/// own marker, so a recorded gateway call is attributable to both the run AND the node —
/// the same technique [`two_node_graph`] uses, and the only way the zero-re-spend
/// assertion can say "`n1` was replayed, `n2` was driven" rather than merely "one call
/// happened".
///
/// The markers are now an attribution device ONLY. They used to be load-bearing for a
/// second, durable reason, and that reason was a bug: `context_refs`' primary key was
/// `(scope_kind, scope_id, ctx_key)` and a `Scope::Run` write carried an EMPTY scope id,
/// so two runs publishing the same node id collided LOUDLY and this suite failed on its
/// second run against a persistent database. SP-OPS-1.1 added `run_id` to the key
/// (analysis §2.3), so bare ids would no longer collide.
///
/// They are kept because the attribution reason above still stands on its own — and
/// because a test that stops needing a workaround is not the place to prove the
/// workaround is gone. That is asserted directly, with deliberately bare keys, by
/// `pg_two_runs_publish_the_same_key_independently_but_one_run_still_collides`.
fn signal_graph(marker: &str, timeout: Option<Duration>) -> Graph {
    let (n1, gate, n2) = signal_graph_ids(marker);
    let model = |id: &NodeId, deps: Vec<orchestrator_core::Dep>| Node {
        id: id.clone(),
        kind: NodeKind::ModelCall {
            chain: "c".into(),
            payload: serde_json::json!({ "prompt": id.0 }),
        },
        deps,
    };
    Graph {
        nodes: vec![
            model(&n1, vec![]),
            Node {
                id: gate.clone(),
                kind: NodeKind::AwaitSignal {
                    timeout,
                    key: None,
                    approvers: None,
                },
                deps: vec![orchestrator_core::Dep::hard(n1.0.clone())],
            },
            model(&n2, vec![orchestrator_core::Dep::hard(gate.0.clone())]),
        ],
    }
}

/// The three node ids of [`signal_graph`], in graph order. A named helper because the test
/// asserts on all three by name and a drifted literal would silently assert nothing.
fn signal_graph_ids(marker: &str) -> (NodeId, NodeId, NodeId) {
    (
        NodeId(format!("n1-{marker}")),
        NodeId(format!("gate-{marker}")),
        NodeId(format!("n2-{marker}")),
    )
}

/// SP-6 s2 AC12: [`signal_graph`]'s shape with the middle node a [`NodeKind::HumanGate`]
/// instead — `n1 → release → n2`, where `release` offers an enumerated menu rather than
/// accepting arbitrary JSON.
///
/// The menu carries BOTH outcomes (`ship` completes, `hold` fails) even though the test
/// only ever picks `ship`: a one-outcome menu would let a `HumanGate` that ignored
/// `GateOutcome` entirely — completing on whatever it was handed — pass the whole e2e.
///
/// Everything else is [`signal_graph`]'s reasoning verbatim, including the run-unique node
/// ids: each `ModelCall`'s prompt IS its node id (so a recorded call is attributable to
/// the run AND the node), and `context_refs`' `(scope_kind, scope_id, ctx_key)` primary
/// key makes a shared bare `n1` collide LOUDLY on this suite's second run against a
/// persistent database.
fn gate_graph(marker: &str, timeout: Option<Duration>) -> Graph {
    let (n1, release, n2) = gate_graph_ids(marker);
    let model = |id: &NodeId, deps: Vec<orchestrator_core::Dep>| Node {
        id: id.clone(),
        kind: NodeKind::ModelCall {
            chain: "c".into(),
            payload: serde_json::json!({ "prompt": id.0 }),
        },
        deps,
    };
    Graph {
        nodes: vec![
            model(&n1, vec![]),
            Node {
                id: release.clone(),
                kind: NodeKind::HumanGate {
                    options: vec![
                        GateOption {
                            name: "ship".into(),
                            outcome: GateOutcome::Complete,
                        },
                        GateOption {
                            name: "hold".into(),
                            outcome: GateOutcome::Fail,
                        },
                    ],
                    timeout,
                    approvers: None,
                },
                deps: vec![orchestrator_core::Dep::hard(n1.0.clone())],
            },
            model(&n2, vec![orchestrator_core::Dep::hard(release.0.clone())]),
        ],
    }
}

/// The three node ids of [`gate_graph`], in graph order — a named helper for the same
/// reason [`signal_graph_ids`] is one.
fn gate_graph_ids(marker: &str) -> (NodeId, NodeId, NodeId) {
    (
        NodeId(format!("n1-{marker}")),
        NodeId(format!("release-{marker}")),
        NodeId(format!("n2-{marker}")),
    )
}

/// SP-6 s3 AC13: the human-backed role this suite asks. Its `system_prompt` is the
/// question, and `backed_by: Human` is the ONLY thing that makes the middle node of
/// [`human_agent_graph`] wait for a person rather than call a model.
///
/// `chain: None`, no `chains`, and — crucially — no `(area, kind)` binding anywhere: a
/// human-backed role has no gateway chain by construction, and `drive_agent` branches
/// BEFORE `resolve_chain` precisely so that shape is legal. If the branch ever moved below
/// the chain resolution, this definition would fail the node rather than pause it, which is
/// why the definition is left un-resolvable on purpose instead of being given a harmless
/// `chain: Some("c")`.
const REVIEWER_PROMPT: &str = "Read the MSA and say whether it permits sub-processing.";

/// What the node hands the role — the model path's first user message, which SP-6 s3's
/// `drive_agent` appends to `assemble_prompt`'s output under a `## Task` heading so the
/// human sees what the model would have seen. Asserted on BOTH sides of the process
/// boundary below.
const REVIEWER_TASK: &str = "the Acme MSA, clause 7";

fn reviewer(timeout: Option<Duration>) -> orchestrator_core::AgentDefinition {
    orchestrator_core::AgentDefinition {
        default_planner: false,
        name: "reviewer".into(),
        area: "review".into(),
        kind: "human".into(),
        chain: None,
        chains: Default::default(),
        grants: Default::default(),
        tools: vec![],
        skills: vec![],
        system_prompt: REVIEWER_PROMPT.into(),
        backed_by: orchestrator_core::AgentBacking::Human { timeout },
        tool_limits: Default::default(),
        confirm_tools: vec![],
        confirm_timeout: None,
        escalate_to: None,
        min_output_tokens: None,
    }
}

/// A registry holding exactly [`reviewer`], for ONE process.
///
/// Called separately by each side of the boundary rather than cloning one `Arc` across it,
/// so the two "processes" share no registry state — the same discipline every other helper
/// in this file applies to pools, journals and gateways.
///
/// **Stated precisely, because it is the one seam this test does NOT carry over the
/// database:** the config here is built in-process on each side rather than read back from
/// `PgConfigStore`, so what is proven below is a human-backed role surviving a
/// process boundary in the JOURNAL and the SCHEDULER — not its `AgentDefinition` surviving
/// a `config_agents` jsonb round-trip. Adjacent coverage, named rather than gestured at:
/// `orchestrator-core`'s `agent_backing_is_serde_defaulted_and_round_trips` covers the
/// serde of a `config_agents` row, and `orchestrator-store`'s
/// `filesystem_source_carries_a_human_backing_through_to_the_registry` covers the authored
/// md → `load` → `Registry::from_config` path. What NOTHING covers today, and this test
/// does not either, is a human-backed definition written to and read back from a live
/// `PgConfigStore`.
///
/// Wiring `PgConfigStore` here instead would also pin a config generation into the
/// fence (`RegistryHandle::from_source`, the way `fresh_worker_pinned` does it), which is
/// the subject of `a_stale_config_generation_fails_a_wake_at_the_fence_before_spending_
/// anything` and not of this one.
fn human_registry(timeout: Option<Duration>) -> std::sync::Arc<orchestrator_core::Registry> {
    Arc::new(orchestrator_core::Registry::default().with_agent(reviewer(timeout)))
}

/// SP-6 s3 AC13: [`gate_graph`]'s shape with the middle node a top-level
/// [`NodeKind::Agent`] pointing at the human-backed [`reviewer`] — `n1 → review → n2`,
/// where `review` is a ROLE answered by a person and takes free text with an actor.
///
/// Top-level deliberately: `drive_agent` refuses a human-backed role in a `Map`/`Loop`
/// body, a loop gate or a planner (design §5.5), so this is the only position in which the
/// node pauses at all.
///
/// **No `timeout` parameter, unlike [`gate_graph`] and [`signal_graph`]**, and that is the
/// design speaking rather than an omission: s3 put the SLA on the ROLE
/// (`AgentBacking::Human { timeout }`) so a role and its deadline travel together and the
/// graph never changes. The deadline is therefore threaded through [`human_registry`].
///
/// Everything else is [`signal_graph`]'s reasoning verbatim, including the run-unique node
/// ids: each `ModelCall`'s prompt IS its node id (so a recorded call is attributable to the
/// run AND the node), and `context_refs`' `(scope_kind, scope_id, ctx_key)` primary key
/// makes a shared bare `n1` collide LOUDLY on this suite's second run against a persistent
/// database.
fn human_agent_graph(marker: &str) -> Graph {
    let (n1, review, n2) = human_agent_graph_ids(marker);
    let model = |id: &NodeId, deps: Vec<orchestrator_core::Dep>| Node {
        id: id.clone(),
        kind: NodeKind::ModelCall {
            chain: "c".into(),
            payload: serde_json::json!({ "prompt": id.0 }),
        },
        deps,
    };
    Graph {
        nodes: vec![
            model(&n1, vec![]),
            Node {
                id: review.clone(),
                kind: NodeKind::Agent {
                    agent: orchestrator_core::AgentRef("reviewer".into()),
                    input: serde_json::json!(REVIEWER_TASK),
                    phase: None,
                    approvers: None,
                },
                deps: vec![orchestrator_core::Dep::hard(n1.0.clone())],
            },
            model(&n2, vec![orchestrator_core::Dep::hard(review.0.clone())]),
        ],
    }
}

/// The three node ids of [`human_agent_graph`], in graph order — a named helper for the
/// same reason [`signal_graph_ids`] is one.
fn human_agent_graph_ids(marker: &str) -> (NodeId, NodeId, NodeId) {
    (
        NodeId(format!("n1-{marker}")),
        NodeId(format!("review-{marker}")),
        NodeId(format!("n2-{marker}")),
    )
}

/// SP-6 s4 AC19: [`human_agent_graph`]'s shape with the middle node a `Loop` whose STOP
/// DECISION is a person's — `n1 → lp → n2`, where `lp` runs a `ModelCall` body and then
/// asks the human-backed [`reviewer`] to pick from `revise | ship` once per iteration.
///
/// The fourth waiting kind, and the only one whose waiting node **exists in no graph**:
/// its id is synthesized per iteration as `"{loop}/{i}/__gate__"` (see
/// [`human_loop_gate_node_ids`]). That is what makes this e2e say something the other
/// three cannot — everything an operator needs to act, the node id and the menu and the
/// question, has to come out of the DATABASE, because there is no graph copy to fall back
/// on even in principle.
///
/// `max_iters: 3` with a `ship` decision on iteration 0, so convergence is a statement
/// about the DECISION rather than about the cap: a `Loop` that ignored the human entirely
/// would run all three iterations and complete `converged: false`, spending two more
/// gateway calls the assertions below count.
///
/// The menu carries BOTH senses of `stops` — `revise` runs another iteration, `ship`
/// converges — for the reason the executor's own fixture does: a one-option menu could not
/// distinguish "the decision was honoured" from "the arm always stops", and `validate_dag`
/// requires at least one `stops: true` in any case.
///
/// **No `timeout` parameter**, exactly like [`human_agent_graph`] and for the same reason:
/// s3 put the SLA on the ROLE (`AgentBacking::Human { timeout }`), and s4's loop gate reads
/// it through the same seam (`human_sla_for`), so the deadline is threaded through
/// [`human_registry`] rather than through the graph.
///
/// Everything else is [`signal_graph`]'s reasoning verbatim, including the run-unique node
/// ids: each `ModelCall`'s prompt IS its node id (so a recorded call is attributable to the
/// run AND the node), and `context_refs`' `(scope_kind, scope_id, ctx_key)` primary key
/// makes a shared bare `n1` collide LOUDLY on this suite's second run against a persistent
/// database. The `Loop`'s own id is run-unique for that reason too — it publishes its
/// aggregate output to the blackboard under it — and so, consequently, is the gate path
/// derived from it.
fn human_loop_gate_graph(marker: &str) -> Graph {
    let (n1, lp, n2, _) = human_loop_gate_node_ids(marker);
    let model = |id: &NodeId, deps: Vec<orchestrator_core::Dep>| Node {
        id: id.clone(),
        kind: NodeKind::ModelCall {
            chain: "c".into(),
            payload: serde_json::json!({ "prompt": id.0 }),
        },
        deps,
    };
    Graph {
        nodes: vec![
            model(&n1, vec![]),
            Node {
                id: lp.clone(),
                kind: NodeKind::Loop {
                    body: LoopBody::ModelCall { chain: "c".into() },
                    // The iteration-0 prompt IS the `Loop`'s own node id, on the same
                    // attribution rule every `ModelCall` here follows. Only iteration 0
                    // carries it: `run_loop` threads each iteration's answer TEXT forward
                    // as the next input, so `calls_for(&log, &lp.0)` counts exactly the
                    // first body call and nothing else — which is what lets the
                    // zero-re-spend assertion below say "the iteration process A paid for
                    // was replayed" rather than "some call did not happen".
                    input: serde_json::json!({ "prompt": lp.0 }),
                    gate: GateSpec::Human {
                        agent: orchestrator_core::AgentRef("reviewer".into()),
                        menu: vec![
                            LoopGateOption {
                                name: "revise".into(),
                                stops: false,
                            },
                            LoopGateOption {
                                name: "ship".into(),
                                stops: true,
                            },
                        ],
                        approvers: None,
                    },
                    max_iters: 3,
                    budget_micro_usd: None,
                    synthesis_reserve_micro_usd: None,
                },
                deps: vec![orchestrator_core::Dep::hard(n1.0.clone())],
            },
            model(&n2, vec![orchestrator_core::Dep::hard(lp.0.clone())]),
        ],
    }
}

/// [`human_loop_gate_graph`]'s three AUTHORED node ids plus the SYNTHESIZED one an operator
/// actually acts on: `(n1, lp, n2, lp/0/__gate__)`.
///
/// The fourth is the point of the helper. `RESERVED_GATE_ID` under the loop's
/// per-iteration path is not in the graph, is not returned by any API, and is discoverable
/// at runtime only from `torii run list-paused` — so a test that hand-wrote the literal
/// would be free to drift from the executor's own construction and pass while asserting
/// nothing. Written here exactly once, in the form an operator types into
/// `torii run gate decide --node`.
fn human_loop_gate_node_ids(marker: &str) -> (NodeId, NodeId, NodeId, NodeId) {
    let lp = NodeId(format!("lp-{marker}"));
    let gate = NodeId(format!("{}/0/__gate__", lp.0));
    (
        NodeId(format!("n1-{marker}")),
        lp,
        NodeId(format!("n2-{marker}")),
        gate,
    )
}

/// [`fresh_context_worker`], but ALSO carrying the human-backed registry — which a real
/// worker gets from its config source and without which `drive_agent` cannot resolve the
/// `AgentRef` at all (`OrchestratorError::UnknownAgent`).
///
/// Its own constructor rather than a parameter on `fresh_context_worker`, so every
/// existing test's wiring stays byte-identical.
async fn fresh_human_worker(
    db: &Db,
    at: DateTime<Utc>,
    timeout: Option<Duration>,
) -> (Scheduler, CallLog) {
    let (exec, journal, clock, calls) = fresh_context_executor(db, at).await;
    let exec = exec.with_registry(human_registry(timeout));
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    (Scheduler::new(store, exec, journal, clock), calls)
}

/// How many recorded gateway calls carried `marker` as their prompt.
fn calls_for(log: &CallLog, marker: &str) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|(_, prompt)| prompt == marker)
        .count()
}

/// A fresh executor over its own pool, journal and content store, clocked at `at`, plus
/// the call log of its own private recording gateway. A separate "process" in every sense
/// that matters: it shares no in-process state with the submitting side — only the
/// database.
async fn fresh_executor(
    db: &Db,
    at: DateTime<Utc>,
) -> (Executor, Arc<PgJournal>, Arc<FakeClock>, CallLog) {
    let journal = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw, calls) = recording_gateway().await;
    let clock = FakeClock::new(at);
    let exec = Executor::new(Arc::new(gw), journal.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    (exec, journal, clock, calls)
}

/// [`fresh_executor`] behind a scheduler — a worker process.
async fn fresh_worker(db: &Db, at: DateTime<Utc>) -> (Scheduler, CallLog) {
    let (exec, journal, clock, calls) = fresh_executor(db, at).await;
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    (Scheduler::new(store, exec, journal, clock), calls)
}

/// SP-DATA-5: [`fresh_worker`], but over a gateway that REPORTS token usage.
///
/// A separate constructor rather than a parameter on `fresh_worker` because the two are
/// not interchangeable under a budget: `recording_gateway` hardcodes `usage: None`, which
/// a budgeted run refuses outright as an unmetered call (spec §4, fail closed). A worker
/// that resumes a budgeted run therefore MUST be metered, and a test that used the
/// recording double here would fail the node instead of completing the run — arriving at
/// a red test by the right rule, which is confusing rather than informative.
async fn fresh_metered_worker(
    db: &Db,
    at: DateTime<Utc>,
    per_call_tokens: u32,
) -> (Scheduler, CallLog) {
    let journal = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw, calls) = metered_gateway(Some(usage(per_call_tokens))).await;
    let clock = FakeClock::new(at);
    let exec = Executor::new(Arc::new(gw), journal.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    (Scheduler::new(store, exec, journal, clock), calls)
}

/// A provider-reported usage of `total` tokens on one call. The input/output split is
/// arbitrary — `Fold::spent` only ever reads `total_tokens`.
fn usage(total: u32) -> TokenUsage {
    TokenUsage {
        input_tokens: total / 2,
        output_tokens: total - total / 2,
        total_tokens: total,
        ..Default::default()
    }
}

/// Like [`fresh_worker`], but ALSO wired with a registry handle freshly loaded from the
/// shared durable config source — exactly how `boot::heavy` wires a real worker
/// (`RegistryHandle::from_source` then `Executor::with_registry_handle`), so
/// `Executor::start` pins `self.version` to `"{fence}#cfg{generation}"` using WHATEVER
/// generation is durably current at the moment this "process" boots, not the raw
/// unversioned fence base the other e2e tests use. Needed only by the fence-composition
/// test below: a worker that never pins a generation can never observe a fence drift.
async fn fresh_worker_pinned(db: &Db, at: DateTime<Utc>) -> (Scheduler, CallLog) {
    fresh_worker_pinned_as(db, at, "v1").await
}

/// [`fresh_worker_pinned`] with the fence base chosen — what `TORII_FENCE_VERSION` sets.
async fn fresh_worker_pinned_as(db: &Db, at: DateTime<Utc>, base: &str) -> (Scheduler, CallLog) {
    let journal = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw, calls) = recording_gateway().await;
    let clock = FakeClock::new(at);
    let config_source = PgConfigStore::new(db.pool().await, db.tenant);
    let handle = RegistryHandle::from_source(&config_source)
        .await
        .expect("a registry handle over the shared config source");
    let exec = Executor::new(Arc::new(gw), journal.clone(), base)
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_registry_handle(handle)
        .with_clock(clock.clone());
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    (Scheduler::new(store, exec, journal, clock), calls)
}

/// SP-6 s1: [`fresh_executor`], but ALSO wired with a durable `PgContextStore` —
/// which is how `boot::heavy` wires every real torii process, and what makes the
/// blackboard half of the signal path observable.
///
/// It matters twice over. A completed node publishes its output to the blackboard
/// (`Executor::publish_context` → a `ContextWrite` keyed by the node id), so with a store
/// wired the signalled gate's PAYLOAD becomes a durable row a third process can read back
/// — the only way to assert the human's answer actually became the node's output without
/// going through a terminal re-`start`, whose `RunOutcome` is empty for a node kind that
/// journals no `NodeCompleted` (see the test below). And `torii`'s own `signal_state` fold
/// treats that same `ContextWrite` as the completion marker for exactly those node kinds,
/// so a store-less run would exercise only its `RunCompleted` backstop.
async fn fresh_context_executor(
    db: &Db,
    at: DateTime<Utc>,
) -> (Executor, Arc<PgJournal>, Arc<FakeClock>, CallLog) {
    let journal = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw, calls) = recording_gateway().await;
    let clock = FakeClock::new(at);
    let exec = Executor::new(Arc::new(gw), journal.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_context_store(Arc::new(PgContextStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    (exec, journal, clock, calls)
}

/// [`fresh_context_executor`] behind a scheduler — the SP-6 s1 worker process.
async fn fresh_context_worker(db: &Db, at: DateTime<Utc>) -> (Scheduler, CallLog) {
    let (exec, journal, clock, calls) = fresh_context_executor(db, at).await;
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    (Scheduler::new(store, exec, journal, clock), calls)
}

/// Exactly one tick through torii's real worker loop. A `watch` receiver that never
/// reaches level 1 for shutdown — `_tx` is kept alive (not dropped) for the duration
/// of the call so `changed()` genuinely never resolves: `--once` must not need a
/// signal to stop.
async fn serve_once(sched: &Scheduler) -> torii::cmd::Outcome {
    let (_tx, rx) = tokio::sync::watch::channel(0u64);
    torii::cmd::worker::serve(
        sched,
        torii::cmd::worker::ServeOpts {
            interval: std::time::Duration::from_millis(10),
            once: true,
        },
        rx,
    )
    .await
    .expect("one tick against a live database")
}

/// Drive `run` through the REAL `worker serve --once` until it LEAVES `Paused`, and return
/// the outcome of the serve that moved it.
///
/// Why a loop rather than the single `serve_once` this replaces: a tick claims at most
/// `CLAIM_BATCH` (64) due rows, `order by next_wake`, out of a `scheduled_runs` table that
/// every suite which has ever paused a run shares. An OLDER backlog — the rows a crashed or
/// red run leaves behind — therefore crowds this test's run out of the first batch, and the
/// serve returns a perfectly healthy `tick complete: 64 run(s) woken` having never touched
/// it. Measured, not theorised: seeding 300 ancient due rows turned three of these tests red
/// with `left: Paused / right: Completed` and one with `left: Paused / right: Failed`, none
/// of which had anything wrong with them.
///
/// This is not a weaker assertion — every caller still asserts the exact terminal status and
/// the exact per-node spend afterwards. It is the same thing a real `torii worker serve`
/// (without `--once`) does: keep ticking. The bound keeps a GENUINE never-woken regression
/// loud and fast rather than trading one flake for a hang.
///
/// Only for callers that expect the run to MOVE. The tests asserting a run stays `Paused`
/// (a wake with no decision) or stays `Cancelled` keep using `serve_once`: for them a
/// crowd-out leaves the row untouched, which is exactly what they assert.
async fn serve_until_settled(
    sched: &Scheduler,
    store: &PgSchedulerStore,
    run: RunId,
) -> torii::cmd::Outcome {
    for _ in 0..16 {
        let served = serve_once(sched).await;
        let status = store.status(run).await.unwrap().map(|s| s.status);
        if status != Some(RunStatus::Paused) {
            return served;
        }
    }
    panic!("`worker serve --once` never moved {run:?} off `paused` in 16 ticks");
}

/// AC8. The full operator loop over a real Postgres:
///
/// 1. **Process A** submits against a warmed-gated gateway → the run pauses, durably.
/// 2. **The operator, light tier** (`run list-paused`, `run status`) sees that pause,
///    reading only what A wrote to the database.
/// 3. **The operator intervenes** (`run wake`) to queue it for the next tick — and the run
///    is still merely `paused` afterwards, because `wake` queues, it does not drive.
/// 4. **Process B** — a fresh store/journal/content-store/gateway — drives it through
///    torii's real `worker serve --once`.
/// 5. The run reaches `Completed`, and process B's gateway saw exactly ONE call for this
///    run: the single un-run node. A's journaled prefix was replayed from the durable
///    journal + CAS, never re-spent.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn the_operator_loop_drives_a_paused_run_to_completion_across_processes() {
    let Some(db) = Db::new().await else { return };

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let graph = one_node_graph(&marker);
    let clock = FakeClock::new(DateTime::<Utc>::from_timestamp(3_000_000, 0).unwrap());

    // ---- Process A: submit against a gated gateway → a durable pause ---------------
    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let exec_a = Executor::new(Arc::new(gated_gateway().await), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    // `|| {}` for the announce hook: `main` passes the `submitted: <id>` print, which a
    // test has no use for.
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a paused run is not an error");
    assert_eq!(submitted.code, torii::errors::EXIT_OK, "{}", submitted.text);
    assert!(
        submitted.text.starts_with("paused:"),
        "the gated run must PAUSE (resumable), not complete or fail: {}",
        submitted.text
    );

    // ---- The operator, light tier: observe A's pause, sharing nothing with A -------
    // A separate pool, and torii's own commands — the operator's real surface.
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    // SP-DATA-5 Task 5: `status`/`wake` need a journal too (spend lives there, not in
    // the scheduler row) — a fresh handle over its OWN connection, same discipline as
    // `store_b`: process B shares nothing in-process with A.
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let listed = torii::cmd::run::list_paused(store_b.as_ref(), journal_b.as_ref(), false)
        .await
        .expect("list-paused");
    assert_eq!(listed.code, torii::errors::EXIT_OK);
    assert!(
        listed.text.contains(&marker),
        "list-paused must surface the durable pause: {}",
        listed.text
    );

    let shown = torii::cmd::run::status(
        store_b.as_ref(),
        &torii::cmd::run::NoWakeAttemptCounts,
        journal_b.as_ref(),
        run,
        true,
    )
    .await
    .expect("status");
    assert_eq!(shown.code, torii::errors::EXIT_OK, "{}", shown.text);
    assert!(
        shown.text.contains(&marker) && shown.text.contains("\"paused\""),
        "status must report THIS run's durable pause: {}",
        shown.text
    );
    let deadline = store_b
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record")
        .next_wake
        .expect("a timed pause has a next_wake");

    // ---- The operator intervenes: queue it for the next tick -----------------------
    // `queued_at` is well past A's own deadline, so the assertion below cannot be
    // satisfied by the pre-existing timer still sitting in the column.
    let queued_at = deadline + Duration::seconds(600);
    let woken = torii::cmd::run::wake(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        queued_at,
        orchestrator_core::RunBudget::default(),
    )
    .await
    .expect("wake");
    assert_eq!(woken.code, torii::errors::EXIT_OK, "{}", woken.text);
    assert!(woken.text.contains("queued for wake"), "{}", woken.text);
    let after_wake = store_b.status(run).await.unwrap().unwrap();
    assert_eq!(
        after_wake.status,
        RunStatus::Paused,
        "wake queues; it does not drive — the run must still be paused"
    );
    assert_eq!(
        after_wake.next_wake,
        Some(queued_at),
        "wake moved the deadline to the operator's `now`"
    );

    // ---- Process B: a FRESH worker drives it --------------------------------------
    // The ONLY thing carried over from A is the run id; everything else B needs — the
    // graph included — it reads out of Postgres.
    let (sched_b, calls_b) = fresh_worker(&db, queued_at + Duration::seconds(1)).await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    // ---- The run completed, and A's journaled prefix was not re-spent --------------
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "the woken run completes in the fresh process: {}",
        served.text
    );
    assert_eq!(
        calls_for(&calls_b, &marker),
        1,
        "exactly the one un-run node, driven once"
    );

    // ---- And the completed work is now MEMOIZED, durably ---------------------------
    // Process C: a third executor, again sharing nothing in-process, re-drives the very
    // same run. Everything it needs to know that `n1` is done — the journal events AND
    // the node's output, materialized from the durable CAS — comes out of Postgres, so
    // it must spend NOTHING. This is the assertion that actually pins "zero re-spend":
    // the `== 1` above would also hold if the journal were amnesiac, because B's node had
    // never run before. Here the node HAS run, in another process, and must not run again.
    let (exec_c, _journal_c, _clock_c, calls_c) =
        fresh_executor(&db, queued_at + Duration::seconds(2)).await;
    let resumed = exec_c
        .start(run, &graph)
        .await
        .expect("re-driving a completed run is a no-op, not an error");
    assert_eq!(
        resumed.completed,
        vec![NodeId("n1".into())],
        "the completed node is folded back out of the durable journal"
    );
    assert_eq!(
        calls_for(&calls_c, &marker),
        0,
        "a completed prefix is replayed from the journal + CAS, never re-spent"
    );
}

/// The other half of the operator's intervene surface, cross-process: `cancel` makes a
/// durable pause permanently un-wakeable, so a LATER worker tick — a fresh scheduler,
/// clocked well past the original deadline — must neither drive the run nor spend a token
/// on it.
///
/// That trailing tick is the whole point. Without it the test would only prove a status
/// column changed; with it, the claim path itself is shown to honour the cancellation,
/// which is the claim `run cancel`'s output actually makes to the operator.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_cancelled_run_is_never_driven_by_a_later_worker_tick() {
    let Some(db) = Db::new().await else { return };

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let clock = FakeClock::new(DateTime::<Utc>::from_timestamp(2_000_000, 0).unwrap());

    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let exec_a = Executor::new(Arc::new(gated_gateway().await), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        one_node_graph(&marker),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a paused run is not an error");
    assert!(submitted.text.starts_with("paused:"), "{}", submitted.text);
    let deadline = store_a
        .status(run)
        .await
        .unwrap()
        .unwrap()
        .next_wake
        .expect("a timed pause has a next_wake");

    // The operator cancels through torii, on a fresh pool.
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let cancelled = torii::cmd::run::cancel(None, store_b.as_ref(), run)
        .await
        .expect("cancel");
    assert_eq!(cancelled.code, torii::errors::EXIT_OK, "{}", cancelled.text);
    assert!(cancelled.text.contains("cancelled"), "{}", cancelled.text);

    // A worker tick an hour past the ORIGINAL deadline must not touch it.
    let (sched_b, calls_b) = fresh_worker(&db, deadline + Duration::seconds(3600)).await;
    let served = serve_once(&sched_b).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Cancelled,
        "a cancelled run stays cancelled across a tick that was past its deadline"
    );
    assert_eq!(
        calls_for(&calls_b, &marker),
        0,
        "a cancelled run must cost nothing"
    );
}

/// AG-8 #163 (gateway v0.16.0): a registry push under a paused run no longer kills it. The
/// fence is `{base}#cfg{generation}`; when only the GENERATION moved between the pause and the
/// wake, the engine re-pins the run to the current generation, journals that it did, and
/// resumes it under the new config.
///
/// 1. **Process A** — pinned to the durably current generation *g* via a real
///    `RegistryHandle::from_source` (how `boot::heavy` wires a worker) — submits against a
///    gated gateway and the run pauses with `RunStarted.version = "v1#cfg{g}"` journaled.
/// 2. **The generation is bumped** through `store_and_bump_if` — the compare-and-swap
///    `torii config push` uses — with the content left untouched.
/// 3. **Process B**, a fresh worker pinned to *g+1*, wakes the run. It must resume, not
///    fail: a `RunRePinned` naming both generations is in the journal, the model is called
///    once, and the run completes.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_config_push_under_a_paused_run_re_pins_it_to_the_new_generation() {
    let Some(db) = Db::new().await else { return };
    // It asserts an exact generation twice — `current == Some(gen_before)` and
    // `gen_after == gen_before + 1`. The generation is this test's TENANT's (TM-8c), so no
    // other test's config write can move it: the isolation a shared lock used to buy.

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let graph = one_node_graph(&marker);
    let clock = FakeClock::new(DateTime::<Utc>::from_timestamp(4_000_000, 0).unwrap());

    // ---- Process A: submit, PINNED to the config generation at submit time ---------
    let config_source = PgConfigStore::new(db.pool().await, db.tenant);
    let handle_a = RegistryHandle::from_source(&config_source)
        .await
        .expect("a registry handle over the shared config source");
    let gen_before = handle_a.snapshot().1;

    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let exec_a = Executor::new(Arc::new(gated_gateway().await), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_registry_handle(handle_a)
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a paused run is not an error");
    assert!(
        submitted.text.starts_with("paused:"),
        "the gated run must PAUSE (resumable): {}",
        submitted.text
    );
    let deadline = store_a
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record")
        .next_wake
        .expect("a timed pause has a next_wake");

    // ---- Bump the generation — the same CAS `torii config push` uses, content held
    // fixed so ONLY the generation moves ---------------------------------------------
    let (cfg, current) = config_source.load_versioned().await.unwrap();
    assert_eq!(
        current,
        Some(gen_before),
        "nothing else may move the tenant's generation between pin and bump"
    );
    let gen_after = config_source
        .store_and_bump_if(&cfg, gen_before)
        .await
        .unwrap()
        .expect("the CAS bump applies against the generation just read");
    assert_eq!(gen_after, gen_before + 1);

    // ---- Process B: a FRESH worker, pinned to the NOW-DRIFTED generation, ticks ----
    let (sched_b, calls_b) = fresh_worker_pinned(&db, deadline + Duration::seconds(1)).await;
    let served = serve_until_settled(&sched_b, store_a.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    // ---- The run RESUMES under the new generation, and says so in its journal -------
    let after = store_a
        .status(run)
        .await
        .unwrap()
        .expect("the schedule record still exists");
    assert_eq!(
        after.status,
        RunStatus::Completed,
        "a wake across a moved generation resumes the run: {after:?}"
    );
    let repins: Vec<(String, String)> = journal_a
        .load(run)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|(_, e)| match e {
            JournalEvent::RunRePinned {
                old_version,
                new_version,
            } => Some((old_version, new_version)),
            _ => None,
        })
        .collect();
    assert_eq!(
        repins,
        vec![(format!("v1#cfg{gen_before}"), format!("v1#cfg{gen_after}"))],
        "the journal must record the generation the run left and the one it resumed under"
    );
    assert_eq!(
        calls_for(&calls_b, &marker),
        1,
        "the resumed run makes its one model call, under process B"
    );
}

/// The fence that remains: a different BASE version (`TORII_FENCE_VERSION`) is not a
/// generation move, and a run paused under one base is never resumed under another. The
/// wake is recorded terminal-`Rejected` (the run never ran under the new base), naming both
/// versions, before anything is spent — and
/// `torii run wake` afterwards says so plainly.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_changed_fence_base_rejects_a_wake_at_the_fence_before_spending_anything() {
    let Some(db) = Db::new().await else { return };
    // It asserts an exact generation twice — `current == Some(gen_before)` and
    // `gen_after == gen_before + 1`. The generation is this test's TENANT's (TM-8c), so no
    // other test's config write can move it: the isolation a shared lock used to buy.

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let graph = one_node_graph(&marker);
    let clock = FakeClock::new(DateTime::<Utc>::from_timestamp(4_000_000, 0).unwrap());

    // ---- Process A: submit, PINNED to the config generation at submit time ---------
    let config_source = PgConfigStore::new(db.pool().await, db.tenant);
    let handle_a = RegistryHandle::from_source(&config_source)
        .await
        .expect("a registry handle over the shared config source");
    let gen_before = handle_a.snapshot().1;

    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let exec_a = Executor::new(Arc::new(gated_gateway().await), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_registry_handle(handle_a)
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a paused run is not an error");
    assert!(
        submitted.text.starts_with("paused:"),
        "the gated run must PAUSE (resumable): {}",
        submitted.text
    );
    let deadline = store_a
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record")
        .next_wake
        .expect("a timed pause has a next_wake");

    // ---- Process B: a FRESH worker, pinned to the NOW-DRIFTED generation, ticks ----
    let (sched_b, calls_b) =
        fresh_worker_pinned_as(&db, deadline + Duration::seconds(1), "v2").await;
    let served = serve_until_settled(&sched_b, store_a.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    // ---- The run is REJECTED at the fence — never Completed, never silently re-Paused ----
    let after = store_a
        .status(run)
        .await
        .unwrap()
        .expect("the schedule record still exists");
    assert_eq!(
        after.status,
        RunStatus::Rejected,
        "a wake under another base version must be recorded terminal-Rejected (it never \
         ran), not failed, completed or re-paused: {after:?}"
    );
    let reason = after.reason.clone().unwrap_or_default();
    assert!(
        reason.contains("version fence mismatch"),
        "the reason must name the fence miss: {reason}"
    );
    assert!(
        reason.contains(&format!("v1#cfg{gen_before}"))
            && reason.contains(&format!("v2#cfg{gen_before}")),
        "the reason must name BOTH the recorded and the current version: {reason}"
    );

    // ---- Zero gateway spend: it must fail AT THE FENCE, before spending anything ---
    assert_eq!(
        calls_for(&calls_b, &marker),
        0,
        "a fence miss must refuse before any model call — this run must cost nothing"
    );

    // ---- `torii run wake` afterwards gives an honest answer, not a silent no-op ----
    let woken = torii::cmd::run::wake(
        store_a.as_ref(),
        journal_a.as_ref(),
        run,
        deadline + Duration::seconds(2),
        orchestrator_core::RunBudget::default(),
    )
    .await
    .expect("wake");
    assert_eq!(
        woken.code,
        torii::errors::EXIT_PRECONDITION,
        "{}",
        woken.text
    );
    assert!(
        woken.text.contains("not queued") && woken.text.contains("rejected"),
        "an operator waking a rejected run must be told plainly, not given a silent no-op: {}",
        woken.text
    );
}

/// SP-DATA-5 AC6 — the per-run token budget, end to end, across a process boundary.
///
/// The one property that cannot be shown in-process: a budget is only worth anything if
/// the ledger is DURABLE. An in-memory counter would restart at zero on every resume, so
/// each wake would let the run spend its whole cap again. Here process A's spend is read
/// back out of Postgres by a process that shares nothing with it.
///
/// 1. **Process A** submits a two-node graph with `--budget-tokens {CAP}` against a
///    gateway that reports `{PER_CALL}` tokens per call. `n1` dispatches (nothing spent
///    yet), `n2` is refused — inside that same drive, so the cap is overshot by exactly
///    ONE call, never by "everything the drive can reach".
///
///    The magnitudes are 10x the fixture this test shipped with, for the reason
///    `run_started_with_budget` records for the in-process suite: under the SP-DATA-5
///    clamp a cap of 100 falls below `MIN_OUTPUT_TOKENS` before the first call, so `n1`
///    never dispatched, nothing was spent, and every assertion below read zero. Every
///    ratio is preserved.
/// 2. The pause is the **HOTL class** — `next_wake` NULL. No amount of waiting refills a
///    budget, so the scheduler must never auto-wake this run; only an operator can.
/// 3. **The operator, light tier** (`run status`) reads spend and cap out of the durable
///    journal — on its own pool, with no model credentials and no gateway at all.
/// 4. **`run wake --budget-tokens {RAISED}`** appends `BudgetRaised` and queues the run.
/// 5. **Process B** — a fresh store/journal/content-store/gateway — drives it through
///    torii's real `worker serve --once` to `Completed`, folding the RAISED cap.
/// 6. **Zero re-spend**, asserted per node: B's gateway saw `n2` exactly once and `n1`
///    NEVER — A's already-paid-for prefix was replayed from the durable journal + CAS.
///    And the final ledger reads `{PER_CALL} * 2`, not `{PER_CALL}`: spend ACCUMULATED
///    across the boundary rather than restarting, which is the whole point of journaling
///    it.
///
/// The numbers in steps 1, 4 and 6 are written as the constant NAMES rather than as
/// literals. The rescale that moved this fixture above the clamp's floor updated step 1
/// and left steps 4 and 6 quoting the old magnitudes — "wake --budget-tokens 1000" when
/// 1000 had become the CAP, and "300, not 150" against an assertion of 3000. This file is
/// `#[cfg_attr(not(have_database_url), ignore)]`, so a dev box's `cargo test --workspace`
/// structurally cannot surface that drift; naming the constants is what stops the next
/// rescale separating them again.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_budget_exhausted_run_is_raised_by_an_operator_and_completes_in_a_fresh_process() {
    let Some(db) = Db::new().await else { return };

    const PER_CALL: u32 = 1_500;
    const CAP: u64 = 1_000;
    const RAISED: u64 = 10_000;

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let (first, second) = (format!("{marker}#n1"), format!("{marker}#n2"));
    let graph = two_node_graph(&marker);
    let clock = FakeClock::new(DateTime::<Utc>::from_timestamp(5_000_000, 0).unwrap());

    // ---- Process A: submit under a cap one call already exceeds --------------------
    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw_a, calls_a) = metered_gateway(Some(usage(PER_CALL))).await;
    let exec_a = Executor::new(Arc::new(gw_a), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget {
            tokens: Some(TokenBudget { total_tokens: CAP }),
            money: None,
        },
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a budget-paused run is not an error");
    assert_eq!(submitted.code, torii::errors::EXIT_OK, "{}", submitted.text);
    assert!(
        submitted.text.starts_with("paused:") && submitted.text.contains("budget:"),
        "an exhausted budget must PAUSE the run (resumable), naming the budget as the \
         cause: {}",
        submitted.text
    );
    assert!(
        submitted.text.contains("n2"),
        "the pause lands on the node that was REFUSED, not the one that spent: {}",
        submitted.text
    );

    // Measured: exactly one call escaped the 1000-token cap.
    assert_eq!(
        (calls_for(&calls_a, &first), calls_for(&calls_a, &second)),
        (1, 0),
        "n1 spends past the cap and n2 is refused — the overshoot is bounded by ONE \
         call. Two calls here would mean the ledger froze for the drive."
    );

    // ---- The pause is the HOTL class: NULL deadline, never auto-woken ---------------
    let paused = store_a
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record");
    assert_eq!(paused.status, RunStatus::Paused);
    assert_eq!(
        paused.next_wake, None,
        "a budget pause has no deadline to auto-wake on — waiting never refills a \
         budget, so only an operator can move this run: {paused:?}"
    );
    assert!(
        paused
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("budget:"),
        "the durable reason must name the budget: {paused:?}"
    );

    // ---- The operator, light tier: read spend out of the DURABLE journal ------------
    // A separate pool and a separate journal handle — this process has no gateway, no
    // model credentials, and shares nothing in-process with A.
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let shown = torii::cmd::run::status(
        store_b.as_ref(),
        &torii::cmd::run::NoWakeAttemptCounts,
        journal_b.as_ref(),
        run,
        false,
    )
    .await
    .expect("status");
    assert_eq!(shown.code, torii::errors::EXIT_OK, "{}", shown.text);
    assert!(
        shown
            .text
            .contains(&format!("spent: {PER_CALL} / budget: {CAP}")),
        "status must show the spend it folded from the journal against the cap: {}",
        shown.text
    );

    // ---- The operator raises the cap and queues the run ----------------------------
    let queued_at = paused.updated_at + Duration::seconds(600);
    let woken = torii::cmd::run::wake(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        queued_at,
        orchestrator_core::RunBudget {
            tokens: Some(TokenBudget {
                total_tokens: RAISED,
            }),
            money: None,
        },
    )
    .await
    .expect("wake");
    assert_eq!(woken.code, torii::errors::EXIT_OK, "{}", woken.text);
    assert!(woken.text.contains("queued for wake"), "{}", woken.text);

    // The raise is DURABLE, and the run is now gateable at the new cap. Without
    // `BudgetRaised` the woken run would fold the ORIGINAL 100, refuse `n2` again and
    // re-pause — permanently stuck, and the feature useless.
    let (spent_before, budget_before) = orchestrator::spend_of(&journal_b.load(run).await.unwrap());
    assert_eq!(
        (spent_before, budget_before),
        (u64::from(PER_CALL), Some(RAISED)),
        "the raise is folded as the effective cap (latest wins), and the spend it is \
         weighed against survived the pause"
    );

    // ---- Process B: a FRESH metered worker drives it to completion ------------------
    let (sched_b, calls_b) =
        fresh_metered_worker(&db, queued_at + Duration::seconds(1), PER_CALL).await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "under the raised cap the fresh process finishes the run: {}",
        served.text
    );

    // ---- Zero re-spend of the completed prefix, per node ----------------------------
    assert_eq!(
        calls_for(&calls_b, &first),
        0,
        "n1 was paid for by process A — B must replay it from the durable journal + \
         CAS, never call the gateway for it again"
    );
    assert_eq!(
        calls_for(&calls_b, &second),
        1,
        "exactly the one un-run node, driven once"
    );

    // ---- The ledger ACCUMULATED across the process boundary -------------------------
    // The assertion an in-memory counter could never satisfy: two calls' worth, not one.
    // A counter that restarted at zero on resume would let every wake re-spend the whole
    // cap.
    let (spent_after, budget_after) = orchestrator::spend_of(&journal_b.load(run).await.unwrap());
    assert_eq!(
        (spent_after, budget_after),
        (u64::from(PER_CALL) * 2, Some(RAISED)),
        "both processes' spend is in ONE durable ledger, folded by effect id"
    );
}

/// AG-12: [`fresh_metered_worker`] over a PRICED chain — a money-capped run refuses an
/// unpriced model before dispatch, so a worker that resumes one must price its chain.
async fn fresh_priced_worker(
    db: &Db,
    at: DateTime<Utc>,
    per_call_tokens: u32,
    usd_per_1k: f64,
) -> (Scheduler, CallLog) {
    let journal = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw, calls) = metered_gateway(Some(usage(per_call_tokens))).await;
    price_single_chain(&gw, usd_per_1k, usd_per_1k).await;
    let clock = FakeClock::new(at);
    let exec = Executor::new(Arc::new(gw), journal.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    (Scheduler::new(store, exec, journal, clock), calls)
}

/// AG-12, the money twin of the token-budget loop above, across a process boundary:
/// `run submit --budget-usd` caps a run, the first call overspends it and the second is
/// refused, `run status` shows the dollars folded from the DURABLE journal, `run wake
/// --budget-usd` moves the cap, and a fresh priced worker finishes the run with the money
/// ledger accumulated across both processes and no re-spend.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_money_capped_run_is_raised_by_an_operator_and_completes_in_a_fresh_process() {
    let Some(db) = Db::new().await else { return };

    // $1 per 1k tokens on both sides, 1500 tokens a call ⇒ every call costs $1.50.
    const PER_CALL: u32 = 1_500;
    const USD_PER_1K: f64 = 1.0;
    const CALL_MICRO_USD: u64 = 1_500_000;

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let (first, second) = (format!("{marker}#n1"), format!("{marker}#n2"));
    let graph = two_node_graph(&marker);
    let at = DateTime::<Utc>::from_timestamp(5_100_000, 0).unwrap();

    // ---- Process A: submit under a $1 cap one call overspends ------------------------
    let cap = torii::cmd::run::parse_budget_usd("1").expect("a dollar");
    let (sched_a, calls_a) = fresh_priced_worker(&db, at, PER_CALL, USD_PER_1K).await;
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget {
            tokens: None,
            money: Some(orchestrator_core::MoneyBudget {
                total_micro_usd: cap,
            }),
        },
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a money-paused run is not an error");
    assert_eq!(submitted.code, torii::errors::EXIT_OK, "{}", submitted.text);
    assert!(
        submitted.text.starts_with("paused:") && submitted.text.contains("n2"),
        "the money cap pauses the run on the node it refused: {}",
        submitted.text
    );
    assert_eq!(
        (calls_for(&calls_a, &first), calls_for(&calls_a, &second)),
        (1, 0)
    );

    // ---- The operator, light tier: dollars from the durable journal ------------------
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let shown = torii::cmd::run::status(
        store_b.as_ref(),
        &torii::cmd::run::NoWakeAttemptCounts,
        journal_b.as_ref(),
        run,
        false,
    )
    .await
    .expect("status");
    assert!(
        shown.text.contains("money spent: $1.50 / budget: $1.00"),
        "{}",
        shown.text
    );

    // ---- The operator moves the money cap and queues the run --------------------------
    let paused = store_b
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record");
    assert_eq!(paused.status, RunStatus::Paused, "{paused:?}");
    let queued_at = paused.updated_at + Duration::seconds(600);
    let raised = torii::cmd::run::parse_budget_usd("10").expect("ten dollars");
    let woken = torii::cmd::run::wake(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        queued_at,
        orchestrator_core::RunBudget {
            tokens: None,
            money: Some(orchestrator_core::MoneyBudget {
                total_micro_usd: raised,
            }),
        },
    )
    .await
    .expect("wake");
    assert_eq!(woken.code, torii::errors::EXIT_OK, "{}", woken.text);
    assert_eq!(
        orchestrator::money_spend_of(&journal_b.load(run).await.unwrap()),
        (CALL_MICRO_USD, Some(raised)),
        "the raise is durable and is what the engine folds as the cap"
    );

    // ---- Process B: a fresh priced worker finishes it ---------------------------------
    let (sched_b, calls_b) =
        fresh_priced_worker(&db, queued_at + Duration::seconds(1), PER_CALL, USD_PER_1K).await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "{}",
        served.text
    );
    assert_eq!(
        (calls_for(&calls_b, &first), calls_for(&calls_b, &second)),
        (0, 1),
        "n1 was paid for by process A and is replayed, never re-bought"
    );
    assert_eq!(
        orchestrator::money_spend_of(&journal_b.load(run).await.unwrap()),
        (2 * CALL_MICRO_USD, Some(raised)),
        "both processes' spend is in ONE durable money ledger"
    );
}

/// AG-15: a Pure `deploy` tool that counts its runs — the executable side of a
/// confirm-before-run tool, shared by nothing across the two "processes".
struct DeployTool(Arc<std::sync::atomic::AtomicUsize>);

impl orchestrator::agent::tools::Tool for DeployTool {
    fn spec(&self) -> orchestrator_core::ToolSpec {
        orchestrator_core::ToolSpec {
            name: "deploy".into(),
            description: Some("ship it".into()),
            input_schema: serde_json::json!({}),
            effect_class: orchestrator_core::EffectClass::Pure,
            ttl_secs: None,
            source: None,
            permissions: Default::default(),
            activation: Default::default(),
            credentials: vec![],
            llm_retry_on_failure: false,
        }
    }
    fn call(
        &self,
        _args: serde_json::Value,
    ) -> Result<serde_json::Value, orchestrator_core::OrchestratorError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(serde_json::json!({ "deployed": true }))
    }
}

/// A model-backed agent that must have each `deploy` call confirmed by a person.
fn deployer_registry() -> Arc<orchestrator_core::Registry> {
    let deployer = orchestrator_core::AgentDefinition {
        default_planner: false,
        name: "deployer".into(),
        area: "ops".into(),
        kind: "deploy".into(),
        chain: Some("c".into()),
        chains: Default::default(),
        grants: Default::default(),
        tools: vec!["deploy".into()],
        skills: vec![],
        system_prompt: "You deploy.".into(),
        backed_by: orchestrator_core::AgentBacking::Model,
        tool_limits: Default::default(),
        confirm_tools: vec!["deploy".into()],
        confirm_timeout: Some(Duration::hours(1)),
        escalate_to: None,
        min_output_tokens: None,
    };
    let tool = DeployTool(Default::default());
    Arc::new(
        orchestrator_core::Registry::default()
            .with_agent(deployer)
            .with_tool(orchestrator::agent::tools::Tool::spec(&tool)),
    )
}

/// One "process" that drives `deployer` over a scripted model, counting its tool runs.
async fn deployer_worker(
    db: &Db,
    at: DateTime<Utc>,
    script: Vec<kernel::types::io::ChatResponse>,
) -> (Scheduler, Arc<std::sync::atomic::AtomicUsize>) {
    let journal = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw, _calls) = orchestrator::test_support::scripted_gateway(script).await;
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let clock = FakeClock::new(at);
    let exec = Executor::new(Arc::new(gw), journal.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_registry(deployer_registry())
        .with_tools(Arc::new(
            orchestrator::agent::tools::ToolRegistry::default()
                .with_tool(Arc::new(DeployTool(runs.clone()))),
        ))
        .with_clock(clock.clone());
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    (Scheduler::new(store, exec, journal, clock), runs)
}

/// AG-15 across a process boundary: process A's agent asks to call a confirm-before-run tool
/// and the run pauses BEFORE the tool runs; the operator, from the durable journal alone,
/// sees the pending call in `list-paused` and `status` and approves it with `run tool
/// approve`; process B resumes, runs the tool exactly once and completes — and the call is no
/// longer listed as pending.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_confirm_before_run_tool_call_is_approved_by_an_operator_and_runs_in_a_fresh_process() {
    let Some(db) = Db::new().await else { return };
    let run = RunId(uuid::Uuid::new_v4());
    let node = NodeId(format!("deploy-{}", run.0));
    let graph = Graph {
        nodes: vec![Node {
            id: node.clone(),
            kind: NodeKind::Agent {
                agent: orchestrator_core::AgentRef("deployer".into()),
                input: serde_json::json!("ship it"),
                phase: None,
                approvers: None,
            },
            deps: vec![],
        }],
    };
    let at = DateTime::<Utc>::from_timestamp(5_200_000, 0).unwrap();

    // ---- Process A: the model asks for `deploy`; the run pauses before it runs ---------
    let (sched_a, runs_a) = deployer_worker(
        &db,
        at,
        vec![orchestrator::test_support::tool_call_response(
            "t1",
            "deploy",
            r#"{"env":"prod"}"#,
        )],
    )
    .await;
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph,
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("submit");
    assert!(submitted.text.starts_with("paused:"), "{}", submitted.text);
    assert_eq!(
        runs_a.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing ran yet"
    );

    // ---- The operator, light tier, from the durable journal ----------------------------
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let call = journal_b
        .load(run)
        .await
        .unwrap()
        .into_iter()
        .find_map(|(_, e)| match e {
            JournalEvent::ToolConfirmAwaited { effect_id, .. } => Some(effect_id.0),
            _ => None,
        })
        .expect("the call asked for confirmation");
    let listed = torii::cmd::run::list_paused(store_b.as_ref(), journal_b.as_ref(), false)
        .await
        .expect("list-paused");
    let row = listed
        .text
        .lines()
        .find(|l| l.starts_with(&run.0.to_string()) && l.contains("tool: deploy"))
        .unwrap_or_else(|| panic!("no tool row:\n{}", listed.text));
    assert!(row.contains(&call) && row.contains("prod"), "{row}");
    let shown = torii::cmd::run::status(
        store_b.as_ref(),
        &torii::cmd::run::NoWakeAttemptCounts,
        journal_b.as_ref(),
        run,
        false,
    )
    .await
    .expect("status");
    assert!(
        shown
            .text
            .contains(&format!("torii run tool approve {} --call {call}", run.0)),
        "{}",
        shown.text
    );

    // On the run's own (fake) clock, inside the confirmation's one-hour deadline.
    let decided_at = at + Duration::seconds(60);
    let approved = torii::cmd::tool::decide(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        &call,
        Some(node.clone()),
        true,
        "alice",
        Some("looks fine"),
        decided_at,
    )
    .await
    .expect("approve");
    assert_eq!(approved.code, torii::errors::EXIT_OK, "{}", approved.text);

    // ---- Process B: a fresh worker runs the approved tool once and completes -----------
    let (sched_b, runs_b) = deployer_worker(
        &db,
        decided_at + Duration::seconds(1),
        vec![orchestrator::test_support::final_response("deployed")],
    )
    .await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "{}",
        served.text
    );
    assert_eq!(
        runs_b.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "ran exactly once"
    );
    assert_eq!(runs_a.load(std::sync::atomic::Ordering::SeqCst), 0);

    // A second decision on the settled call is refused, and nothing is written.
    let again = torii::cmd::tool::decide(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        &call,
        None,
        false,
        "bob",
        None,
        decided_at,
    )
    .await
    .expect("refusal");
    assert_eq!(
        again.code,
        torii::errors::EXIT_PRECONDITION,
        "{}",
        again.text
    );
}

/// SP-6 s1 AC7 — the HITL loop, end to end, across a process boundary.
///
/// SP-DATA-4's e2e above proves the HOTL loop: an operator *outside* the run resumes it,
/// and `force_wake` is a RESUME, not a DECISION. This is the other half — a graph that is
/// DESIGNED to wait for a human, and an operator who carries an ANSWER back into it.
///
/// 1. **Process A** submits `n1 → gate → n2`. `n1` costs a real token; `gate` (an
///    `AwaitSignal` with a one-hour timeout) journals its ABSOLUTE deadline and pauses the
///    run durably, with `n2` never reached.
/// 2. **The operator, light tier** (`run list-paused`) names the awaiting NODE and its
///    deadline — read from the durable journal on its own pool, sharing nothing with A.
///    The scheduler row alone could not answer this: it is run-level.
/// 3. **`run signal`** journals the answer and queues the wake. The run is still merely
///    `paused` afterwards, because signalling queues; it does not drive.
/// 4. **Process B** — a fresh store/journal/content-store/context-store/gateway — drives
///    it through torii's real `worker serve --once`.
/// 5. The run reaches `Completed`, and the human's payload is the gate's durable output.
/// 6. **Zero re-spend, per node:** B's gateway saw `n2` exactly once and `n1` NEVER.
///
/// **Completion is asserted through the scheduler's `RunStatus` and the journal's
/// `RunCompleted`, never through a terminal re-`start`'s `RunOutcome`.** That is not
/// squeamishness: `run_await_signal` journals no `NodeCompleted` (matching `Branch` and
/// `Subgraph`), and a re-`start` of an already-TERMINAL run rebuilds `outputs`/`completed`
/// from exactly those events — so it would report an empty outcome here for a reason that
/// has nothing to do with signalling. That is the documented fresh-vs-terminal limitation
/// `run_subgraph` already carries, and "fixing" it for one node kind would make
/// `AwaitSignal` divergent from its siblings. The durable blackboard is correct throughout,
/// which is what the `context_refs` read below actually demonstrates.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_signalled_gate_is_answered_by_an_operator_and_completes_in_a_fresh_process() {
    let Some(db) = Db::new().await else { return };

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let (n1, gate, n2) = signal_graph_ids(&marker);
    // An hour out, so the deadline is far beyond every instant this test reaches: the run
    // is due at T+1h and nothing else can make it claimable. That is what turns the
    // completion assertion into a statement about the SIGNAL — without the delivery below,
    // process B's tick simply would not claim this run at all.
    let graph = signal_graph(&marker, Some(Duration::hours(1)));
    let t0 = DateTime::<Utc>::from_timestamp(6_000_000, 0).unwrap();
    let clock = FakeClock::new(t0);

    // ---- Process A: the prefix is paid for, then the gate pauses the run -------------
    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw_a, calls_a) = recording_gateway().await;
    let exec_a = Executor::new(Arc::new(gw_a), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_context_store(Arc::new(PgContextStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a gate-paused run is not an error");
    assert_eq!(submitted.code, torii::errors::EXIT_OK, "{}", submitted.text);
    assert!(
        submitted.text.starts_with("paused:") && submitted.text.contains("await_signal"),
        "the gate must PAUSE the run (resumable), naming itself as the cause: {}",
        submitted.text
    );

    // The prefix is REAL — this is the spend the zero-re-spend assertion later protects.
    assert_eq!(
        (calls_for(&calls_a, &n1.0), calls_for(&calls_a, &n2.0)),
        (1, 0),
        "n1 spends; n2 is behind the gate and must not have run"
    );

    let deadline = t0 + Duration::hours(1);
    let paused = store_a
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record");
    assert_eq!(paused.status, RunStatus::Paused);
    assert_eq!(
        paused.next_wake,
        Some(deadline),
        "the pause carries the gate's ABSOLUTE deadline, so the scheduler re-arms on the \
         same instant however often the run is woken early: {paused:?}"
    );

    // ---- The operator, light tier: WHICH node is waiting, and until when? ------------
    // A separate pool and a separate journal handle — no gateway, no model credentials,
    // nothing in-process shared with A.
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let listed = torii::cmd::run::list_paused(store_b.as_ref(), journal_b.as_ref(), false)
        .await
        .expect("list-paused");
    assert_eq!(listed.code, torii::errors::EXIT_OK, "{}", listed.text);
    assert!(
        listed.text.contains("AWAITING A SIGNAL") && listed.text.contains(&gate.0),
        "list-paused must name the awaiting NODE, folded out of A's durable journal — an \
         operator cannot signal what they cannot discover: {}",
        listed.text
    );
    assert!(
        listed.text.contains(&format!(
            "deadline {}",
            deadline.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )),
        "…and the deadline it will fail at: {}",
        listed.text
    );

    // ---- The operator answers ---------------------------------------------------------
    // A minute in — far short of the hour — so the gate is genuinely still waiting and the
    // completion below cannot be the timeout firing.
    let signalled_at = t0 + Duration::seconds(60);
    let payload = serde_json::json!({ "decision": "approved", "note": "reviewed by ops" });
    let answered = torii::cmd::run::signal(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        gate.clone(),
        payload.clone(),
        signalled_at,
    )
    .await
    .expect("signal");
    assert_eq!(answered.code, torii::errors::EXIT_OK, "{}", answered.text);
    assert!(
        answered.text.starts_with("signalled:") && answered.text.contains(&gate.0),
        "{}",
        answered.text
    );

    // Signalling QUEUES; it does not drive — exactly what the message claims.
    let after_signal = store_b.status(run).await.unwrap().unwrap();
    assert_eq!(
        (after_signal.status, after_signal.next_wake),
        (RunStatus::Paused, Some(signalled_at)),
        "the answer is journaled and the wake is queued, but a worker tick does the \
         driving: {after_signal:?}"
    );

    // ---- Process B: a FRESH worker drives it ------------------------------------------
    // The only thing carried over from A is the run id; the graph included, everything
    // else B needs it reads out of Postgres.
    let (sched_b, calls_b) = fresh_context_worker(&db, signalled_at + Duration::seconds(1)).await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    // ---- The run completed — asserted at the scheduler AND in the journal --------------
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "the signalled run runs to completion in the fresh process: {}",
        served.text
    );
    let events = journal_b.load(run).await.unwrap();
    assert!(
        events
            .iter()
            .any(|(_, e)| matches!(e, JournalEvent::RunCompleted)),
        "…and says so durably, in the journal the scheduler read it from"
    );

    // ---- ZERO RE-SPEND of the completed prefix, per node --------------------------------
    // `calls_for` counts the recording gateway's calls whose PROMPT is the node id — so
    // this is attributable to this run and this node, not a global "did anything happen".
    // A bare total would be meaningless: `tick()` legitimately drives every due run in the
    // shared `scheduled_runs` table, leftovers from other suites included.
    assert_eq!(
        calls_for(&calls_b, &n1.0),
        0,
        "n1 was paid for by process A — B must replay it from the durable journal + CAS, \
         never call the gateway for it again"
    );
    assert_eq!(
        calls_for(&calls_b, &n2.0),
        1,
        "exactly the one node the answer unblocked, driven once"
    );

    // ---- The gate's deadline was recorded ONCE and never moved --------------------------
    // Two drives (A's pause, B's completion) and exactly one `SignalAwaited`. A deadline
    // recomputed as `now + timeout` per execution would journal a second one, an hour
    // later — the never-expires bug, which no assertion above would notice.
    let awaited: Vec<_> = events
        .iter()
        .filter_map(|(_, e)| match e {
            JournalEvent::SignalAwaited { node, deadline } if node == &gate => Some(*deadline),
            _ => None,
        })
        .collect();
    assert_eq!(
        awaited,
        vec![Some(deadline)],
        "the gate records its absolute deadline once, at first execution, and folds it \
         thereafter"
    );

    // ---- The human's answer IS the gate's durable output ---------------------------------
    // Read back through a THIRD context store on its own pool, so this is the durable row,
    // not B's in-process blackboard. Not asserted via a terminal re-`start`: see this
    // test's doc comment for why that would be empty here.
    let ctx = PgContextStore::new(db.pool().await, db.tenant);
    let published = ctx
        .get(run, Scope::Run, ContextKey(gate.0.clone()))
        .await
        .unwrap()
        .expect("the completed gate published its output to the durable blackboard");
    assert_eq!(
        ctx.load(&published).await.unwrap(),
        payload,
        "the operator's payload — unredacted, because a decision matches no credential \
         shape — is what the gate returned into the graph"
    );
}

/// SP-6 s2 AC12 — a `HumanGate` decided in one process is honoured by a FRESH worker in
/// another, over real Postgres, with zero token re-spend.
///
/// **DEV/CI-GATED: this test requires `DATABASE_URL` and is skipped without it, so it does
/// NOT run in the default `cargo test --workspace`.** That is why the in-process tests in
/// `cmd::gate` and `cmd::run` cover the same arms — the menu validation, the required
/// reason, the cross-refusals, the fold. This test exists for the one property none of
/// them can express: that the menu, the decision and the memoized prefix are all DURABLE,
/// read back by a process that shares nothing in-memory with the one that wrote them.
///
/// 1. **Process A** submits `n1 → release → n2`. `n1` costs a real token; `release` (a
///    `HumanGate` with a one-hour timeout and a `ship | hold` menu) journals its menu and
///    its ABSOLUTE deadline, and pauses the run durably with `n2` never reached.
/// 2. **The operator, light tier** (`run list-paused`) names the awaiting node AND ITS
///    MENU on its OWN pool — folded out of A's durable `GateAwaited`, with no graph in
///    hand. An operator cannot decide what they cannot see.
/// 3. **Discrimination: a bare `run wake` is a RESUME, not a DECISION.** A worker tick
///    after it re-pauses the run untouched — which is what makes step 5's completion a
///    statement about the DECISION rather than about the wake that accompanied it.
/// 4. **`run gate decide --option ship`** delivers on a THIRD pool, journaling
///    `GateDecided` and queuing the wake.
/// 5. **Process B** — a fresh store/journal/content-store/context-store/gateway — drives
///    it through torii's real `worker serve --once` to `Completed`.
/// 6. **Zero re-spend is ATTRIBUTABLE, not an empty log:** B's gateway calls are filtered
///    by PROMPT, which IS the node id, and the same filter returns 1 for `n2` and 0 for
///    `n1`. A bare total would prove nothing — `tick()` legitimately drives every due run
///    in the shared `scheduled_runs` table.
///
/// Completion is asserted through the scheduler's `RunStatus`, the journal's
/// `RunCompleted` and the durable blackboard — never through a terminal re-`start`'s
/// `RunOutcome`, which is empty for this node-kind family for reasons that have nothing to
/// do with gating. See the `AwaitSignal` e2e above for that argument in full.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_human_gate_decided_in_another_process_completes_the_run() {
    let Some(db) = Db::new().await else { return };

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let (n1, release, n2) = gate_graph_ids(&marker);
    // An hour out, so the deadline is far beyond every instant this test reaches: nothing
    // but an operator can make this run claimable, which is what turns the completion
    // below into a statement about the DECISION.
    let graph = gate_graph(&marker, Some(Duration::hours(1)));
    let t0 = DateTime::<Utc>::from_timestamp(7_000_000, 0).unwrap();
    let clock = FakeClock::new(t0);

    // ---- Process A: the prefix is paid for, then the gate asks and pauses -------------
    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw_a, calls_a) = recording_gateway().await;
    let exec_a = Executor::new(Arc::new(gw_a), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_context_store(Arc::new(PgContextStore::new(db.pool().await, db.tenant)))
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a gate-paused run is not an error");
    assert_eq!(submitted.code, torii::errors::EXIT_OK, "{}", submitted.text);
    assert!(
        submitted.text.starts_with("paused:") && submitted.text.contains("human_gate"),
        "the gate must PAUSE the run (resumable), naming itself as the cause: {}",
        submitted.text
    );

    // The prefix is REAL — this is the spend the zero-re-spend assertion later protects.
    assert_eq!(
        (calls_for(&calls_a, &n1.0), calls_for(&calls_a, &n2.0)),
        (1, 0),
        "n1 spends; n2 is behind the gate and must not have run"
    );

    let deadline = t0 + Duration::hours(1);
    let paused = store_a
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record");
    assert_eq!(paused.status, RunStatus::Paused);
    assert_eq!(
        paused.next_wake,
        Some(deadline),
        "the pause carries the gate's ABSOLUTE deadline, so the scheduler re-arms on the \
         same instant however often the run is woken early: {paused:?}"
    );

    // ---- The operator, light tier: WHICH node is waiting, and on WHAT choices? --------
    // A separate pool and a separate journal handle — no gateway, no model credentials,
    // nothing in-process shared with A. The menu comes out of the durable `GateAwaited`;
    // `list-paused` has no graph in hand and must not need one.
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let listed = torii::cmd::run::list_paused(store_b.as_ref(), journal_b.as_ref(), false)
        .await
        .expect("list-paused");
    assert_eq!(listed.code, torii::errors::EXIT_OK, "{}", listed.text);
    // The MENU is asserted on the gate's OWN row INSIDE the awaiting block, never merely
    // somewhere in the output — and both halves of that are load-bearing. `scheduled_runs`
    // is global, so a bare `contains("ship")` could be satisfied by a leftover row from
    // another suite; and this run's own TABLE row already carries the menu incidentally,
    // because the executor's pause reason lists it (`human_gate: waiting for a decision on
    // node release-… (ship | hold)`). Searching the whole output found that line first and
    // passed with the awaiting block missing the menu entirely — the assertion has to be
    // anchored past the header to mean anything.
    let block = listed
        .text
        .split_once("AWAITING A SIGNAL")
        .unwrap_or_else(|| {
            panic!(
                "list-paused must render the awaiting block for a gate:\n{}",
                listed.text
            )
        })
        .1;
    let row = block
        .lines()
        .find(|l| l.starts_with(&marker) && l.contains(&release.0))
        .unwrap_or_else(|| {
            panic!(
                "the awaiting block must name the awaiting NODE — an operator cannot \
                 decide on what they cannot discover:\n{}",
                listed.text
            )
        });
    assert!(
        row.contains("gate:"),
        "…and must mark it a GATE, which takes a named option rather than the raw JSON \
         `run signal` delivers: {row}"
    );
    assert!(
        row.contains("ship") && row.contains("hold"),
        "…and its MENU, so the choices are visible without reading the graph: {row}"
    );
    assert!(
        row.contains(&format!(
            "deadline {}",
            deadline.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )),
        "…and the deadline it will FAIL at: {row}"
    );

    // ---- Discrimination: a bare `wake` is a RESUME, not a DECISION --------------------
    // Without this the completion below would be ambiguous: `gate decide` also queues a
    // wake, so a `HumanGate` that completed on ANY resume would pass every assertion after
    // it. Here the very same run is woken with no decision on the journal, driven by a
    // real worker tick, and must come back untouched.
    let woken_at = t0 + Duration::seconds(60);
    let woken = torii::cmd::run::wake(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        woken_at,
        orchestrator_core::RunBudget::default(),
    )
    .await
    .expect("wake");
    assert_eq!(woken.code, torii::errors::EXIT_OK, "{}", woken.text);
    let (sched_w, calls_w) = fresh_context_worker(&db, woken_at + Duration::seconds(1)).await;
    let served_w = serve_once(&sched_w).await;
    assert_eq!(served_w.code, torii::errors::EXIT_OK, "{}", served_w.text);
    let after_wake = store_b.status(run).await.unwrap().unwrap();
    assert_eq!(
        (after_wake.status, after_wake.next_wake),
        (RunStatus::Paused, Some(deadline)),
        "a wake with no decision must leave the gate waiting, re-armed on the deadline it \
         RECORDED — never completed, never failed: {after_wake:?}"
    );
    assert_eq!(
        (calls_for(&calls_w, &n1.0), calls_for(&calls_w, &n2.0)),
        (0, 0),
        "and it must cost nothing: n1 replays from the durable journal + CAS, and n2 is \
         still behind an unanswered gate"
    );

    // ---- The operator decides, on a THIRD pool ---------------------------------------
    // Two minutes in — far short of the hour — so the gate is genuinely still waiting and
    // the completion below cannot be the timeout firing.
    let decided_at = t0 + Duration::seconds(120);
    let store_c = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_c = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let decided = torii::cmd::gate::decide(
        store_c.as_ref(),
        journal_c.as_ref(),
        run,
        release.clone(),
        "ship",
        "ops",
        Some("reviewed by ops"),
        decided_at,
    )
    .await
    .expect("decide");
    assert_eq!(decided.code, torii::errors::EXIT_OK, "{}", decided.text);
    assert!(
        decided.text.starts_with("decided:") && decided.text.contains(&release.0),
        "{}",
        decided.text
    );

    // Deciding QUEUES; it does not drive — exactly what the message claims.
    let after_decide = store_c.status(run).await.unwrap().unwrap();
    assert_eq!(
        (after_decide.status, after_decide.next_wake),
        (RunStatus::Paused, Some(decided_at)),
        "the decision is journaled and the wake is queued, but a worker tick does the \
         driving: {after_decide:?}"
    );

    // ---- Process B: a FRESH worker drives it -----------------------------------------
    // The only thing carried over from A is the run id; everything else B needs — the
    // graph included — it reads out of Postgres.
    let (sched_b, calls_b) = fresh_context_worker(&db, decided_at + Duration::seconds(1)).await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    // ---- The run completed — asserted at the scheduler AND in the journal --------------
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "the decided run runs to completion in the fresh process: {}",
        served.text
    );
    let events = journal_b.load(run).await.unwrap();
    assert!(
        events
            .iter()
            .any(|(_, e)| matches!(e, JournalEvent::RunCompleted)),
        "…and says so durably, in the journal the scheduler read it from"
    );

    // ---- ZERO RE-SPEND of the completed prefix, per node --------------------------------
    // Attributable, not an empty log: `calls_for` counts the recording gateway's calls
    // whose PROMPT is the node id, so the SAME filter that returns 1 for `n2` returns 0 for
    // `n1`. A bare total would be meaningless — `tick()` legitimately drives every due run
    // in the shared `scheduled_runs` table, leftovers from other suites included.
    assert_eq!(
        calls_for(&calls_b, &n1.0),
        0,
        "n1 was paid for by process A — B must replay it from the durable journal + CAS, \
         never call the gateway for it again"
    );
    assert_eq!(
        calls_for(&calls_b, &n2.0),
        1,
        "exactly the one node the decision unblocked, driven once"
    );

    // ---- The gate asked ONCE: one menu, one deadline, across three drives ---------------
    // A's pause, the bare wake's re-pause and B's completion — and exactly one
    // `GateAwaited`. A menu re-published per execution would let an author edit a live
    // run's graph and retroactively change what a human's recorded answer meant; a
    // deadline recomputed as `now + timeout` would be the never-expires bug. Neither is
    // visible to any assertion above.
    let awaited: Vec<_> = events
        .iter()
        .filter_map(|(_, e)| match e {
            JournalEvent::GateAwaited {
                node,
                deadline,
                options,
            } if node == &release => Some((
                *deadline,
                options.iter().map(|o| o.name.clone()).collect::<Vec<_>>(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        awaited,
        vec![(Some(deadline), vec!["ship".to_string(), "hold".to_string()])],
        "the gate publishes its menu and its absolute deadline once, at first execution, \
         and folds them thereafter"
    );

    // ---- The human's decision IS the gate's durable output ------------------------------
    // Read back through a THIRD context store on its own pool, so this is the durable row,
    // not B's in-process blackboard. `{decision, actor, note}` is the shape a downstream
    // `Branch` matches on, which is why the whole object is asserted rather than the name.
    let ctx = PgContextStore::new(db.pool().await, db.tenant);
    let published = ctx
        .get(run, Scope::Run, ContextKey(release.0.clone()))
        .await
        .unwrap()
        .expect("the completed gate published its decision to the durable blackboard");
    assert_eq!(
        ctx.load(&published).await.unwrap(),
        serde_json::json!({
            "decision": "ship",
            "actor": "ops",
            "note": "reviewed by ops",
        }),
        "the operator's decision — who, what and why — is what the gate returned into the \
         graph"
    );
}

/// SP-6 s3 AC13 — a human-backed ROLE, end to end, across a process boundary.
///
/// The third waiting kind (SP-6 s4's human loop gate is the fourth). s1's `AwaitSignal`
/// waits for arbitrary JSON and s2's `HumanGate` for a named option; here the waiting
/// thing is an ordinary top-level
/// [`NodeKind::Agent`] whose `AgentRef` happens to resolve to an `AgentBacking::Human`
/// definition — so the GRAPH is the model-backed graph, unchanged, and the substitution
/// lives entirely in the registry. That is the property this test exists to show over a
/// process boundary:
///
/// 1. **Process A** submits `n1 → review → n2`. `n1` costs a real gateway call; `review`
///    journals its QUESTION and takes a durable, timed pause.
/// 2. **The operator, light tier** (`run list-paused`) reads that question out of the
///    database on its OWN pool — no gateway, no model credentials, no graph in hand.
/// 3. **Discrimination**: a bare `run wake` is a RESUME, not an ANSWER. The run comes back
///    still paused, re-armed on the same instant, having spent nothing.
/// 4. **The operator answers** on a THIRD pool (`run agent answer --text … --as …`).
/// 5. **Process B** — a fresh store/journal/content-store/context-store/gateway/registry,
///    sharing nothing in-process with A — drives it through torii's real
///    `worker serve --once` to `Completed`.
/// 6. **Zero re-spend**, asserted per node, and the human's free text is the node's durable
///    OUTPUT under `"text"` — the same key a model-backed agent writes, which is what lets
///    a downstream node consume it without knowing a person produced it.
///
/// **`DATABASE_URL`-gated, and the consequence is worth stating plainly: with no database
/// this test RETURNS EARLY and is counted as PASSED while exercising nothing.** The raw
/// stderr `SKIP` line [`db_url`] writes is the only signal that happened. It is not
/// `#[ignore]`d, and it cannot be: `#[ignore]` is a compile-time attribute and cannot be
/// conditioned on an environment variable. (s2's spec claimed this suite was `#[ignore]`d.
/// It never was, and the claim is repeated here only to kill it.)
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_human_backed_agent_answered_in_another_process_completes_the_run() {
    let Some(db) = Db::new().await else { return };

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let (n1, review, n2) = human_agent_graph_ids(&marker);
    let graph = human_agent_graph(&marker);
    // An hour out, so the deadline is far beyond every instant this test reaches: nothing
    // but an operator can make this run claimable, which is what turns the completion
    // below into a statement about the ANSWER.
    let sla = Some(Duration::hours(1));
    let t0 = DateTime::<Utc>::from_timestamp(8_000_000, 0).unwrap();
    let clock = FakeClock::new(t0);

    // ---- Process A: the prefix is paid for, then the role asks and pauses -------------
    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw_a, calls_a) = recording_gateway().await;
    let exec_a = Executor::new(Arc::new(gw_a), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_context_store(Arc::new(PgContextStore::new(db.pool().await, db.tenant)))
        .with_registry(human_registry(sla))
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a role-paused run is not an error");
    assert_eq!(submitted.code, torii::errors::EXIT_OK, "{}", submitted.text);
    assert!(
        submitted.text.starts_with("paused:") && submitted.text.contains("human_agent"),
        "the human-backed role must PAUSE the run (resumable), naming itself as the cause \
         — not fail it, and not fall through to the model path: {}",
        submitted.text
    );

    // The prefix is REAL — this is the spend the zero-re-spend assertion later protects.
    // `n2` is behind the role and `review` itself resolves no chain at all, so a `2` here
    // would mean the human branch had been bypassed.
    assert_eq!(
        (calls_for(&calls_a, &n1.0), calls_for(&calls_a, &n2.0)),
        (1, 0),
        "n1 spends; n2 is behind the unanswered role and must not have run"
    );

    let deadline = t0 + Duration::hours(1);
    let paused = store_a
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record");
    assert_eq!(paused.status, RunStatus::Paused);
    assert_eq!(
        paused.next_wake,
        Some(deadline),
        "the pause carries the role's ABSOLUTE deadline, so the scheduler re-arms on the \
         same instant however often the run is woken early: {paused:?}"
    );

    // ---- The operator, light tier: WHICH node is waiting, and on WHAT question? -------
    // A separate pool and a separate journal handle — no gateway, no model credentials,
    // no registry, nothing in-process shared with A. The question comes out of the durable
    // `AgentAwaited`; `list-paused` has neither the graph nor the config in hand and must
    // not need either.
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let listed = torii::cmd::run::list_paused(store_b.as_ref(), journal_b.as_ref(), false)
        .await
        .expect("list-paused");
    assert_eq!(listed.code, torii::errors::EXIT_OK, "{}", listed.text);
    // The question is asserted on this run's OWN row INSIDE the awaiting block, and both
    // anchors are load-bearing — but NOT for the gate e2e's reason, which an earlier
    // version of this comment copied down here and which is FALSE for a role. A gate's
    // pause reason really does list its menu (`human_gate: waiting for a decision on node
    // release-… (ship | hold)`), so for a gate a whole-output `contains("ship")` passes off
    // the TABLE row with the awaiting block empty. A human-backed role's pause reason
    // carries the node id and the deadline and NOTHING else — `executor/human.rs` builds it
    // from exactly those two — so the question cannot leak into the table that way. The
    // assertion below pins that, because the whole argument for anchoring rests on it.
    //
    // What makes each anchor load-bearing here, both observed against a live database
    // rather than reasoned about:
    //
    //   * `starts_with(marker)` + the node id, because `scheduled_runs` is GLOBAL and every
    //     human-backed run in this suite asks the IDENTICAL question — one `REVIEWER_PROMPT`
    //     const, one registry. A run left paused by an earlier failed invocation is still
    //     listed, so this block legitimately renders a STRANGER's `agent:` row carrying the
    //     same prompt, and an unanchored `listed.text.contains(REVIEWER_PROMPT)` is
    //     satisfied by it. Two consecutive runs against one database rendered exactly that:
    //     two `agent:` rows differing only in their run and node ids.
    //   * `split_once` past the header, because the TABLE row above ALSO starts with the
    //     marker and names the node (its reason interpolates the node id), so an unanchored
    //     `find` lands there first — and that line satisfies `contains("agent:")` through
    //     the `human_agent:` prefix of its reason. Unanchored, the kind assertion below
    //     would pass on a line that is not in the awaiting block at all.
    let first_match = listed
        .text
        .lines()
        .find(|l| l.starts_with(&marker) && l.contains(&review.0))
        .expect("at minimum, this run's own table row");
    assert!(
        !first_match.contains(REVIEWER_PROMPT),
        "a role's pause reason must NOT carry the question — it is the node id and the \
         deadline only. If it ever does, the anchoring argument above changes and the \
         question assertions stop distinguishing the awaiting block from the table: \
         {first_match}"
    );
    let block = listed
        .text
        .split_once("AWAITING A SIGNAL")
        .unwrap_or_else(|| {
            panic!(
                "list-paused must render the awaiting block for a human-backed role:\n{}",
                listed.text
            )
        })
        .1;
    let row = block
        .lines()
        .find(|l| l.starts_with(&marker) && l.contains(&review.0))
        .unwrap_or_else(|| {
            panic!(
                "the awaiting block must name the awaiting NODE — an operator cannot \
                 answer what they cannot discover:\n{}",
                listed.text
            )
        });
    assert!(
        row.contains("agent:"),
        "…and must mark it an AGENT, which takes free text rather than the named option a \
         gate takes or the raw JSON `run signal` delivers — the three verbs refuse each \
         other, so a mislabelled row sends an operator to a refusal: {row}"
    );
    assert!(
        row.contains(REVIEWER_PROMPT) && row.contains(REVIEWER_TASK),
        "…and the QUESTION, both halves of it: the role's standing instructions AND the \
         node's input under `## Task`. The input half is the one Task 4's review found \
         missing (finding 4, fixed in 367daf6) — a reviewer asked to judge a contract with \
         no contract named — so it is asserted here too, at the surface an operator \
         actually reads: {row}"
    );
    assert!(
        row.contains(&format!(
            "deadline {}",
            deadline.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )),
        "…and the deadline it will FAIL at: {row}"
    );

    // ---- Discrimination: a bare `wake` is a RESUME, not an ANSWER --------------------
    // Without this the completion below would be ambiguous: `agent answer` also queues a
    // wake, so a role that completed on ANY resume — on an empty answer, on a default —
    // would pass every assertion after it. Here the very same run is woken with no answer
    // on the journal, driven by a real worker tick, and must come back untouched.
    let woken_at = t0 + Duration::seconds(60);
    let woken = torii::cmd::run::wake(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        woken_at,
        orchestrator_core::RunBudget::default(),
    )
    .await
    .expect("wake");
    assert_eq!(woken.code, torii::errors::EXIT_OK, "{}", woken.text);
    let (sched_w, calls_w) = fresh_human_worker(&db, woken_at + Duration::seconds(1), sla).await;
    let served_w = serve_once(&sched_w).await;
    assert_eq!(served_w.code, torii::errors::EXIT_OK, "{}", served_w.text);
    let after_wake = store_b.status(run).await.unwrap().unwrap();
    assert_eq!(
        (after_wake.status, after_wake.next_wake),
        (RunStatus::Paused, Some(deadline)),
        "a wake with no answer must leave the role waiting, re-armed on the deadline it \
         RECORDED — never completed, never failed: {after_wake:?}"
    );
    assert_eq!(
        (calls_for(&calls_w, &n1.0), calls_for(&calls_w, &n2.0)),
        (0, 0),
        "and it must cost nothing: n1 replays from the durable journal + CAS, and n2 is \
         still behind an unanswered role"
    );

    // ---- The operator answers, on a THIRD pool ---------------------------------------
    // Two minutes in — far short of the hour — so the role is genuinely still waiting and
    // the completion below cannot be the timeout firing.
    const ANSWER: &str = "Clause 7 permits sub-processing with 30 days' written notice.";
    let answered_at = t0 + Duration::seconds(120);
    let store_c = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_c = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let delivered = torii::cmd::human::answer(
        store_c.as_ref(),
        journal_c.as_ref(),
        run,
        review.clone(),
        ANSWER,
        "counsel",
        answered_at,
    )
    .await
    .expect("answer");
    assert_eq!(delivered.code, torii::errors::EXIT_OK, "{}", delivered.text);
    assert!(
        delivered.text.starts_with("answered:") && delivered.text.contains(&review.0),
        "{}",
        delivered.text
    );

    // Answering QUEUES; it does not drive — exactly what the message claims.
    let after_answer = store_c.status(run).await.unwrap().unwrap();
    assert_eq!(
        (after_answer.status, after_answer.next_wake),
        (RunStatus::Paused, Some(answered_at)),
        "the answer is journaled and the wake is queued, but a worker tick does the \
         driving: {after_answer:?}"
    );

    // ---- Process B: a FRESH worker drives it -----------------------------------------
    // The only things carried over from A are the run id and the config — everything else
    // B needs, the graph included, it reads out of Postgres. (Why the config is rebuilt
    // rather than read back: see `human_registry`.)
    let (sched_b, calls_b) = fresh_human_worker(&db, answered_at + Duration::seconds(1), sla).await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    // ---- The run completed — asserted at the scheduler AND in the journal -------------
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "the answered run runs to completion in the fresh process: {}",
        served.text
    );
    let events = journal_b.load(run).await.unwrap();
    assert!(
        events
            .iter()
            .any(|(_, e)| matches!(e, JournalEvent::RunCompleted)),
        "…and says so durably, in the journal the scheduler read it from"
    );

    // ---- ZERO RE-SPEND of the completed prefix, per node ------------------------------
    // Attributable, not an empty log: `calls_for` counts the recording gateway's calls
    // whose PROMPT is the node id, so the SAME filter that returns 1 for `n2` returns 0 for
    // `n1`. A bare total would be meaningless — `tick()` legitimately drives every due run
    // in the shared `scheduled_runs` table, leftovers from other suites included.
    assert_eq!(
        calls_for(&calls_b, &n1.0),
        0,
        "n1 was paid for by process A — B must replay it from the durable journal + CAS, \
         never call the gateway for it again"
    );
    assert_eq!(
        calls_for(&calls_b, &n2.0),
        1,
        "exactly the one node the answer unblocked, driven once"
    );

    // ---- The role asked ONCE: one question, one deadline, across three drives ----------
    // A's pause, the bare wake's re-pause and B's completion — and exactly one
    // `AgentAwaited`. A question re-published per execution would let an author edit a live
    // run's config and retroactively change what a human's recorded answer meant; a
    // deadline recomputed as `now + timeout` would be the never-expires bug. Neither is
    // visible to any assertion above.
    //
    // The question is asserted WHOLE here rather than by substring as the listing row was:
    // the row is capped for display, the journal is not, and this is the durable value.
    let awaited: Vec<_> = events
        .iter()
        .filter_map(|(_, e)| match e {
            JournalEvent::AgentAwaited {
                node,
                deadline,
                prompt,
            } if node == &review => Some((*deadline, prompt.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(awaited.len(), 1, "exactly one ask, ever: {awaited:?}");
    let (asked_deadline, question) = &awaited[0];
    assert_eq!(
        *asked_deadline,
        Some(deadline),
        "the role publishes its ABSOLUTE deadline once, at first execution, and folds it \
         thereafter"
    );
    // Start and end rather than full equality, because the middle is the `## Context`
    // section `assemble_prompt` renders from `n1`'s durable blackboard output — real, and
    // deliberately not pinned here, since asserting a `ModelCall`'s output shape would make
    // this test fail for a reason that has nothing to do with human-backed roles.
    assert!(
        question.starts_with(REVIEWER_PROMPT),
        "the question opens with the role's standing instructions: {question:?}"
    );
    assert!(
        question.ends_with(&format!("\n\n## Task\n{REVIEWER_TASK}")),
        "…and closes with the node's input under `## Task`, which is what the model would \
         have received as its first user message: {question:?}"
    );

    // ---- The human's answer IS the role's durable output --------------------------------
    // Read back through a THIRD context store on its own pool, so this is the durable row,
    // not B's in-process blackboard.
    //
    // `"text"` is deliberately the SAME key a model-backed agent writes, which is what lets
    // a downstream `Branch` or prompt consume a human's answer without knowing it was
    // human; `"actor"` is the part a model output has no equivalent of, and it is what makes
    // the run auditable after the fact.
    let ctx = PgContextStore::new(db.pool().await, db.tenant);
    let published = ctx
        .get(run, Scope::Run, ContextKey(review.0.clone()))
        .await
        .unwrap()
        .expect("the completed role published its answer to the durable blackboard");
    assert_eq!(
        ctx.load(&published).await.unwrap(),
        serde_json::json!({ "text": ANSWER, "actor": "counsel" }),
        "the human's free text — and who gave it — is what the role returned into the graph"
    );
}

/// SP-6 s4 AC19 — a `Loop` whose stop decision is a PERSON's, end to end, across a process
/// boundary. The property the whole durable stack exists for, applied to the newest thing
/// in it.
///
/// The fourth waiting kind, and the one whose cross-process claim is strongest, because its
/// waiting node **exists in no graph**. s1's `AwaitSignal`, s2's `HumanGate` and s3's
/// human-backed `Agent` are all authored nodes: an operator holding the submitted graph
/// could in principle discover them without the database. A loop gate's id is SYNTHESIZED
/// per iteration (`"{loop}/{i}/__gate__"`), and its menu and question are composed at
/// runtime from the registry and from the iteration's own model output — so every single
/// thing needed to act on it, and to interpret the answer afterwards, has to survive in
/// Postgres or the run is unrecoverable.
///
/// 1. **Process A** submits `n1 → lp → n2`. `n1` costs a real gateway call and so does the
///    `Loop`'s iteration 0; the gate then journals its QUESTION, its MENU and its ABSOLUTE
///    deadline at the reserved path, and takes a durable, timed pause with `n2` unreached.
/// 2. **The operator, light tier** (`run list-paused`) discovers the synthesized node, its
///    menu and its question on its OWN pool — no gateway, no model credentials, no graph
///    and no registry in hand.
/// 3. **Discrimination**: a bare `run wake` is a RESUME, not a DECISION. The run comes back
///    still paused, re-armed on the same instant, having spent nothing. Without this the
///    completion in step 5 would be ambiguous, since `gate decide` queues a wake too.
/// 4. **The operator decides** on a THIRD pool, through torii's own `run gate decide
///    --option ship` — the same command path a person types, not a hand-appended event.
/// 5. **Process B** — a fresh store/journal/content-store/context-store/gateway/registry,
///    sharing nothing in-process with A — drives it through torii's real
///    `worker serve --once`, and the run reaches `Completed`.
/// 6. **The decision was HONOURED, not merely survived:** the loop converged on iteration
///    0 (`converged: true, iterations: 1`, read back from the durable blackboard), so
///    `revise`'s two further iterations were never spent; and the zero-re-spend assertion
///    is per node, `n1` and the iteration-0 body both replayed from the durable journal +
///    CAS while `n2` — the node the decision unblocked — is driven exactly once.
///
/// Completion is asserted through the scheduler's `RunStatus`, the journal's `RunCompleted`
/// and the durable blackboard, never through a terminal re-`start`'s `RunOutcome`. See the
/// `AwaitSignal` e2e above for that argument in full.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_loop_gate_decided_in_another_process_resumes_and_converges() {
    let Some(db) = Db::new().await else { return };

    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let (n1, lp, n2, gate) = human_loop_gate_node_ids(&marker);
    let graph = human_loop_gate_graph(&marker);
    // An hour out, so the deadline is far beyond every instant this test reaches: nothing
    // but an operator can make this run claimable, which is what turns the convergence
    // below into a statement about the DECISION.
    let sla = Some(Duration::hours(1));
    let t0 = DateTime::<Utc>::from_timestamp(9_000_000, 0).unwrap();
    let clock = FakeClock::new(t0);

    // ---- Process A: the prefix and iteration 0 are paid for, then the gate asks --------
    let store_a = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_a = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw_a, calls_a) = recording_gateway().await;
    let exec_a = Executor::new(Arc::new(gw_a), journal_a.clone(), "v1")
        .with_content_store(Arc::new(PgContentStore::new(db.pool().await, db.tenant)))
        .with_context_store(Arc::new(PgContextStore::new(db.pool().await, db.tenant)))
        .with_registry(human_registry(sla))
        .with_clock(clock.clone());
    let sched_a = Scheduler::new(store_a.clone(), exec_a, journal_a.clone(), clock.clone());
    let submitted = torii::cmd::run::submit(
        &sched_a,
        run,
        graph.clone(),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a gate-paused run is not an error");
    assert_eq!(submitted.code, torii::errors::EXIT_OK, "{}", submitted.text);
    assert!(
        submitted.text.starts_with("paused:") && submitted.text.contains("loop_gate"),
        "the human loop gate must PAUSE the run (resumable), naming itself as the cause — \
         not fail it, and not decide the loop's own convergence: {}",
        submitted.text
    );

    // The prefix is REAL — this is the spend the zero-re-spend assertions later protect.
    // The `Loop`'s iteration 0 is half of it, and that half is the one this slice adds: a
    // gate that spends nothing itself still sits behind an iteration that did.
    assert_eq!(
        (
            calls_for(&calls_a, &n1.0),
            calls_for(&calls_a, &lp.0),
            calls_for(&calls_a, &n2.0)
        ),
        (1, 1, 0),
        "n1 and the Loop's iteration 0 both spend; n2 is behind the undecided gate and \
         must not have run"
    );

    let deadline = t0 + Duration::hours(1);
    let paused = store_a
        .status(run)
        .await
        .unwrap()
        .expect("a schedule record");
    assert_eq!(paused.status, RunStatus::Paused);
    assert_eq!(
        paused.next_wake,
        Some(deadline),
        "the pause carries the gate's ABSOLUTE deadline, so the scheduler re-arms on the \
         same instant however often the run is woken early: {paused:?}"
    );

    // ---- The operator, light tier: WHICH node, on WHAT menu, about WHAT output? --------
    // A separate pool and a separate journal handle — no gateway, no model credentials, no
    // registry, nothing in-process shared with A. Everything asserted here is folded out of
    // A's durable `LoopGateAwaited`, and for this kind there is nowhere else it COULD come
    // from: `list-paused` holds no graph, and the graph would not contain this node anyway.
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let listed = torii::cmd::run::list_paused(store_b.as_ref(), journal_b.as_ref(), false)
        .await
        .expect("list-paused");
    assert_eq!(listed.code, torii::errors::EXIT_OK, "{}", listed.text);
    // Anchored on this run's OWN row INSIDE the awaiting block, for both of the reasons the
    // two e2es above record. `scheduled_runs` is GLOBAL, so a leftover paused run from an
    // earlier invocation is legitimately listed too and an unanchored `contains("ship")`
    // could be satisfied by a stranger's row. And this run's own TABLE row already carries
    // the menu incidentally, because the executor's pause reason recites it
    // (`loop_gate: waiting for a decision on node lp-…/0/__gate__ (revise | ship)`) — so a
    // whole-output search finds the menu with the awaiting block empty, which is exactly
    // how the `HumanGate` e2e's first cut passed while asserting nothing.
    let block = listed
        .text
        .split_once("AWAITING A SIGNAL")
        .unwrap_or_else(|| {
            panic!(
                "list-paused must render the awaiting block for a loop gate:\n{}",
                listed.text
            )
        })
        .1;
    let row = block
        .lines()
        .find(|l| l.starts_with(&marker) && l.contains(&gate.0))
        .unwrap_or_else(|| {
            panic!(
                "the awaiting block must name the SYNTHESIZED gate node — it is in no \
                 graph, so this listing is the only place an operator can learn it \
                 exists:\n{}",
                listed.text
            )
        });
    assert!(
        row.contains("loop gate:"),
        "…and must mark it a LOOP GATE rather than a `gate:` or an `agent:` row. The kind \
         decides the verb, and a mislabelled row sends an operator to a refusal for a node \
         they had correctly identified: {row}"
    );
    assert!(
        row.contains("revise") && row.contains("ship"),
        "…and its MENU, which is the vocabulary `gate decide --option` validates against: \
         {row}"
    );
    assert!(
        row.contains(REVIEWER_PROMPT),
        "…and the QUESTION, which for this kind is not redundant with the menu: 'which \
         option' is meaningless without 'of what'. The role's standing instructions are \
         its opening: {row}"
    );
    assert!(
        row.contains("canned-response"),
        "…composed over the ITERATION OUTPUT — the work the person is actually judging, \
         which exists nowhere but in this run's own journal: {row}"
    );
    assert!(
        row.contains(&format!(
            "deadline {}",
            deadline.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )),
        "…and the deadline it will FAIL at: {row}"
    );

    // ---- Discrimination: a bare `wake` is a RESUME, not a DECISION --------------------
    // Without this the convergence below would be ambiguous: `gate decide` also queues a
    // wake, so a loop gate that converged on ANY resume would pass every assertion after
    // it. Here the very same run is woken with no decision on the journal, driven by a real
    // worker tick, and must come back untouched.
    let woken_at = t0 + Duration::seconds(60);
    let woken = torii::cmd::run::wake(
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        woken_at,
        orchestrator_core::RunBudget::default(),
    )
    .await
    .expect("wake");
    assert_eq!(woken.code, torii::errors::EXIT_OK, "{}", woken.text);
    let (sched_w, calls_w) = fresh_human_worker(&db, woken_at + Duration::seconds(1), sla).await;
    let served_w = serve_once(&sched_w).await;
    assert_eq!(served_w.code, torii::errors::EXIT_OK, "{}", served_w.text);
    let after_wake = store_b.status(run).await.unwrap().unwrap();
    assert_eq!(
        (after_wake.status, after_wake.next_wake),
        (RunStatus::Paused, Some(deadline)),
        "a wake with no decision must leave the gate waiting, re-armed on the deadline it \
         RECORDED — never converged, never failed: {after_wake:?}"
    );
    assert_eq!(
        (
            calls_for(&calls_w, &n1.0),
            calls_for(&calls_w, &lp.0),
            calls_for(&calls_w, &n2.0)
        ),
        (0, 0, 0),
        "and it must cost nothing: n1 and iteration 0 replay from the durable journal + \
         CAS, and n2 is still behind an undecided gate"
    );

    // ---- The operator decides, on a THIRD pool ---------------------------------------
    // Two minutes in — far short of the hour — so the gate is genuinely still waiting and
    // the convergence below cannot be the timeout firing.
    //
    // `note: None` because a loop gate's decision records none: `LoopGateDecided` is
    // `{node, option, actor}`, and `decide` REFUSES a `--note` on this kind rather than
    // dropping it silently. Passing `Some` here would not test the note, it would test the
    // refusal — and get exit 2 instead of a decision.
    let decided_at = t0 + Duration::seconds(120);
    let store_c = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_c = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let decided = torii::cmd::gate::decide(
        store_c.as_ref(),
        journal_c.as_ref(),
        run,
        gate.clone(),
        "ship",
        "ops",
        None,
        decided_at,
    )
    .await
    .expect("decide");
    assert_eq!(decided.code, torii::errors::EXIT_OK, "{}", decided.text);
    assert!(
        decided.text.starts_with("decided:") && decided.text.contains(&gate.0),
        "{}",
        decided.text
    );

    // Deciding QUEUES; it does not drive — exactly what the message claims.
    let after_decide = store_c.status(run).await.unwrap().unwrap();
    assert_eq!(
        (after_decide.status, after_decide.next_wake),
        (RunStatus::Paused, Some(decided_at)),
        "the decision is journaled and the wake is queued, but a worker tick does the \
         driving: {after_decide:?}"
    );

    // ---- Process B: a FRESH worker drives it -----------------------------------------
    // The only things carried over from A are the run id and the config — everything else
    // B needs, the graph included, it reads out of Postgres. (Why the config is rebuilt
    // rather than read back: see `human_registry`.)
    let (sched_b, calls_b) = fresh_human_worker(&db, decided_at + Duration::seconds(1), sla).await;
    let served = serve_until_settled(&sched_b, store_b.as_ref(), run).await;
    assert_eq!(served.code, torii::errors::EXIT_OK, "{}", served.text);

    // ---- The run completed — asserted at the scheduler AND in the journal -------------
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed,
        "the decided run runs to completion in the fresh process: {}",
        served.text
    );
    let events = journal_b.load(run).await.unwrap();
    assert!(
        events
            .iter()
            .any(|(_, e)| matches!(e, JournalEvent::RunCompleted)),
        "…and says so durably, in the journal the scheduler read it from"
    );

    // ---- ZERO RE-SPEND of the completed prefix, per node -------------------------------
    // Attributable, not an empty log: `calls_for` counts the recording gateway's calls
    // whose PROMPT is the node id, so the SAME filter that returns 1 for `n2` returns 0 for
    // `n1` and for the iteration-0 body. A bare total would be meaningless — `tick()`
    // legitimately drives every due run in the shared `scheduled_runs` table, leftovers
    // from other suites included.
    assert_eq!(
        (calls_for(&calls_b, &n1.0), calls_for(&calls_b, &lp.0)),
        (0, 0),
        "n1 and the Loop's iteration 0 were paid for by process A — B must replay both \
         from the durable journal + CAS, never call the gateway for them again"
    );
    assert_eq!(
        calls_for(&calls_b, &n2.0),
        1,
        "exactly the one node the decision unblocked, driven once"
    );

    // ---- The gate asked ONCE, at the synthesized path, and asked nothing more ----------
    // A's pause, the bare wake's re-pause and B's convergence — and exactly one
    // `LoopGateAwaited`, at iteration 0's path and no other. Two things would be invisible
    // to every assertion above: a question or menu re-published per drive (which would let
    // an author edit a live run's CONFIG and retroactively change what the human's answer
    // meant, since the menu is what the decision is resolved against), and a gate asked for
    // an iteration the `ship` decision should have prevented from running at all.
    let asked: Vec<_> = events
        .iter()
        .filter_map(|(_, e)| match e {
            JournalEvent::LoopGateAwaited {
                node,
                deadline,
                prompt,
                menu,
            } => Some((node.clone(), *deadline, prompt.clone(), menu.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(asked.len(), 1, "exactly one ask, ever: {asked:?}");
    let (asked_node, asked_deadline, question, asked_menu) = &asked[0];
    assert_eq!(
        asked_node, &gate,
        "at the reserved `{{loop}}/{{i}}/__gate__` path of iteration 0 — the id the \
         operator was shown and typed back"
    );
    assert_eq!(
        *asked_deadline,
        Some(deadline),
        "the gate publishes its ABSOLUTE deadline once, at first execution, and folds it \
         thereafter"
    );
    assert_eq!(
        asked_menu,
        &vec![
            LoopGateOption {
                name: "revise".into(),
                stops: false,
            },
            LoopGateOption {
                name: "ship".into(),
                stops: true,
            },
        ],
        "the whole menu is journaled VERBATIM — names, order and `stops` — because it is \
         what the decision is resolved against on the far side of the process boundary"
    );
    // Asserted WHOLE-ish rather than by substring as the listing row was: the row is capped
    // for display, the journal is not, and this is the durable value the operator's
    // decision was made against.
    assert!(
        question.starts_with(REVIEWER_PROMPT),
        "the question opens with the gate role's standing instructions: {question:?}"
    );
    assert!(
        question.contains("canned-response"),
        "…carries the iteration output under `## Context`, which is what is being judged: \
         {question:?}"
    );
    assert!(
        question.ends_with("`revise` (run another iteration), `ship` (stop the loop)."),
        "…and closes with the synthesized ask, each option annotated with what picking it \
         does to the LOOP — so the durable question is self-contained and a person is not \
         guessing which name ends the run: {question:?}"
    );

    // ---- The decision was HONOURED, and the loop CONVERGED on it ------------------------
    // Read back through a THIRD context store on its own pool, so this is the durable row,
    // not B's in-process blackboard.
    //
    // `converged: true` with `iterations: 1` is the assertion that distinguishes this from
    // every weaker thing that also ends in `Completed`. A `Loop` that ignored the human and
    // ran to its `max_iters: 3` cap would complete too — best-effort, `converged: false` —
    // and would have spent two more gateway calls on iterations nobody authorized. This is
    // therefore also where "the menu is read from the JOURNAL" pays off across the
    // boundary: process B resolved `ship` against A's journaled `stops: true`.
    let ctx = PgContextStore::new(db.pool().await, db.tenant);
    let published = ctx
        .get(run, Scope::Run, ContextKey(lp.0.clone()))
        .await
        .unwrap()
        .expect("the completed Loop published its output to the durable blackboard");
    let out = ctx.load(&published).await.unwrap();
    assert_eq!(
        (out.get("converged"), out.get("iterations")),
        (Some(&serde_json::json!(true)), Some(&serde_json::json!(1))),
        "the human's `ship` stopped the loop after iteration 0 — not the `max_iters: 3` \
         cap, which would have completed `converged: false` after two more paid \
         iterations: {out}"
    );

    // And the SETTLEMENT is durable, at the same synthesized path. This is the row that
    // makes the honoured decision survive a clock that has moved past the gate's deadline:
    // `run_human_loop_gate` replays it instead of re-deriving a verdict, so a later wake of
    // this run cannot retroactively kill a loop every person answered inside their SLA.
    assert_eq!(
        events
            .iter()
            .filter_map(|(_, e)| match e {
                JournalEvent::LoopGateSettled { node, option } if node == &gate =>
                    Some(option.clone()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec!["ship".to_string()],
        "the drive that honoured the decision settled it durably, once, naming the option \
         it honoured"
    );
}

/// AG-13: an issuer for `db`'s tenant — a user in a `hard`-capped team (`cap` dollars) under an
/// uncapped org root. Returns `(user, team, root)`.
async fn capped_issuer(db: &Db, cap: &str) -> (uuid::Uuid, uuid::Uuid, uuid::Uuid) {
    let pool = db.pool().await;
    let (user, team, root) = (
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
    );
    sqlx::query(
        "insert into core.unit_levels (tenant_id, level, label) \
         select $1, l, 'L' || l from generate_series(0, 4) l",
    )
    .bind(db.tenant)
    .execute(&pool)
    .await
    .unwrap();
    for (unit, parent, level, name, cap) in [
        (root, None, 0, "Org", None),
        (team, Some(root), 2, "Team", Some(cap)),
    ] {
        sqlx::query(
            "insert into core.org_units (tenant_id, id, parent_id, level, name) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(db.tenant)
        .bind(unit)
        .bind(parent)
        .bind(level)
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into governance.nodes (tenant_id, id, org_unit_id, cap_amount, modified_by) \
             values ($1, $2, $2, $3::numeric, 'torii-e2e')",
        )
        .bind(db.tenant)
        .bind(unit)
        .bind(cap)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("insert into core.profiles (id, display_name) values ($1, 'torii-e2e')")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into core.memberships (profile_id, tenant_id, assigned_by) values ($1, $2, 't')",
    )
    .bind(user)
    .bind(db.tenant)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into core.unit_members (tenant_id, unit_id, profile_id) values ($1, $2, $3)",
    )
    .bind(db.tenant)
    .bind(team)
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    (user, team, root)
}

async fn node_spent(db: &Db, node: uuid::Uuid) -> String {
    sqlx::query_scalar(
        "select spent_amount::text from governance.nodes where tenant_id = $1 and id = $2",
    )
    .bind(db.tenant)
    .bind(node)
    .fetch_one(&db.pool().await)
    .await
    .unwrap()
}

/// AG-13 (#49), done-when: a run submitted by a user whose unit has $1 of headroom gets a limit of
/// $1, the engine pauses it there, and the unit's budget node — and every node above it — records
/// what the run spent. A raise past the headroom is refused; once finance raises the unit's cap
/// the run's limit can follow, and the worker that finishes it records the rest. Postgres, per
/// tenant.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_run_is_limited_to_its_issuers_headroom_paused_there_and_its_spend_recorded_on_the_nodes()
{
    let Some(db) = Db::new().await else { return };
    let (user, team, root) = capped_issuer(&db, "1").await;
    let charges = torii_core::run_budget::RunCharges::new(db.pool().await, db.tenant);

    // $1 per 1k tokens on both sides, 1500 tokens a call ⇒ every call costs $1.50.
    const PER_CALL: u32 = 1_500;
    const USD_PER_1K: f64 = 1.0;
    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let (first, second) = (format!("{marker}#n1"), format!("{marker}#n2"));
    let at = DateTime::<Utc>::from_timestamp(5_200_000, 0).unwrap();

    // ---- Process A: submitted as the user, no explicit limit -------------------------
    let (sched_a, calls_a) = fresh_priced_worker(&db, at, PER_CALL, USD_PER_1K).await;
    let journal_a = PgJournal::new(db.pool().await, db.tenant);
    let issuer = user.to_string();
    let charging_a = torii::cmd::run::Charging {
        charges: &charges,
        journal: &journal_a,
        user: Some(&issuer),
    };
    let submitted = torii::cmd::run::submit_charged(
        Some(&charging_a),
        &sched_a,
        run,
        two_node_graph(&marker),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        &pricing(true),
        || {},
    )
    .await
    .expect("a money-paused run is not an error");
    assert!(
        submitted.text.starts_with("paused:") && submitted.text.contains("n2"),
        "the engine pauses the run at its issuer's headroom: {}",
        submitted.text
    );
    assert_eq!(
        (calls_for(&calls_a, &first), calls_for(&calls_a, &second)),
        (1, 0)
    );
    assert_eq!(
        orchestrator::money_spend_of(&journal_a.load(run).await.unwrap()),
        (1_500_000, Some(1_000_000)),
        "the run's limit is the unit's $1 of headroom"
    );
    assert_eq!(
        (node_spent(&db, team).await, node_spent(&db, root).await),
        ("1.500000".to_string(), "1.500000".to_string()),
        "the run's spend is on the unit's node and every node above it"
    );

    // ---- The operator raises it: past the (now exhausted) headroom is refused --------
    let store_b = Arc::new(PgSchedulerStore::new(db.pool().await, db.tenant));
    let journal_b = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let charging_b = torii::cmd::run::Charging {
        charges: &charges,
        journal: journal_b.as_ref(),
        user: None,
    };
    let queued_at = store_b.status(run).await.unwrap().unwrap().updated_at + Duration::seconds(600);
    let money = |usd: &str| orchestrator_core::RunBudget {
        tokens: None,
        money: Some(orchestrator_core::MoneyBudget {
            total_micro_usd: torii::cmd::run::parse_budget_usd(usd).unwrap(),
        }),
    };
    let refused = torii::cmd::run::wake_charged(
        Some(&charging_b),
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        queued_at,
        money("2"),
    )
    .await
    .expect("a refusal is an outcome");
    assert_eq!(
        refused.code,
        torii::errors::EXIT_PRECONDITION,
        "{}",
        refused.text
    );
    assert!(
        refused.text.contains("exceeds the headroom"),
        "{}",
        refused.text
    );
    assert_eq!(
        orchestrator::money_spend_of(&journal_b.load(run).await.unwrap()).1,
        Some(1_000_000),
        "a refused raise writes nothing"
    );

    // ---- Finance raises the unit's cap to $5; the run's limit may follow --------------
    sqlx::query("update governance.nodes set cap_amount = 5 where tenant_id = $1 and id = $2")
        .bind(db.tenant)
        .bind(team)
        .execute(&db.pool().await)
        .await
        .unwrap();
    let woken = torii::cmd::run::wake_charged(
        Some(&charging_b),
        store_b.as_ref(),
        journal_b.as_ref(),
        run,
        queued_at,
        money("4"),
    )
    .await
    .expect("wake");
    assert_eq!(woken.code, torii::errors::EXIT_OK, "{}", woken.text);

    // ---- Process B: a worker finishes it and records the rest -------------------------
    let (sched_b, calls_b) =
        fresh_priced_worker(&db, queued_at + Duration::seconds(1), PER_CALL, USD_PER_1K).await;
    let settling = torii::cmd::worker::Settling {
        inner: &sched_b,
        charging: &charging_b,
    };
    for _ in 0..16 {
        let (_tx, rx) = tokio::sync::watch::channel(0u64);
        torii::cmd::worker::serve(
            &settling,
            torii::cmd::worker::ServeOpts {
                interval: std::time::Duration::from_millis(10),
                once: true,
            },
            rx,
        )
        .await
        .expect("one tick");
        if store_b.status(run).await.unwrap().unwrap().status != RunStatus::Paused {
            break;
        }
    }
    assert_eq!(
        store_b.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(
        (calls_for(&calls_b, &first), calls_for(&calls_b, &second)),
        (0, 1)
    );
    assert_eq!(
        (node_spent(&db, team).await, node_spent(&db, root).await),
        ("3.000000".to_string(), "3.000000".to_string()),
        "the worker recorded the rest of the run's spend, once"
    );
}

/// G1-2 (wave B review): a charged submit whose `submit` fails before `enqueue` commits (here:
/// its scheduler's store answers the duplicate pre-check but refuses the insert) leaves no orphan charge behind — the charge row is deleted
/// and its reservation released, so the run id and the issuer's headroom are both free again.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_charged_submit_that_fails_before_its_enqueue_leaves_no_charge_and_no_reservation() {
    let Some(db) = Db::new().await else { return };
    let (user, team, _root) = capped_issuer(&db, "1").await;
    let charges = torii_core::run_budget::RunCharges::new(db.pool().await, db.tenant);
    let at = DateTime::<Utc>::from_timestamp(5_300_000, 0).unwrap();
    let journal = Arc::new(PgJournal::new(db.pool().await, db.tenant));
    let (gw, _calls) = metered_gateway(Some(usage(1_500))).await;
    price_single_chain(&gw, 1.0, 1.0).await;
    let clock = FakeClock::new(at);
    let exec = Executor::new(Arc::new(gw), journal.clone(), "v1").with_clock(clock.clone());
    // A tenant that does not exist: `status` reads nothing, `enqueue` violates the tenant FK.
    let store = Arc::new(PgSchedulerStore::new(db.pool().await, uuid::Uuid::new_v4()));
    let sched = Scheduler::new(store, exec, journal.clone(), clock);

    let run = RunId(uuid::Uuid::new_v4());
    let issuer = user.to_string();
    let charging = torii::cmd::run::Charging {
        charges: &charges,
        journal: journal.as_ref(),
        user: Some(&issuer),
    };
    let out = torii::cmd::run::submit_charged(
        Some(&charging),
        &sched,
        run,
        two_node_graph(&run.0.to_string()),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        &pricing(true),
        || {},
    )
    .await;
    assert!(
        out.is_err(),
        "the store fault is reported: {:?}",
        out.map(|o| o.text)
    );
    let left: i64 = sqlx::query_scalar(
        "select count(*) from runs.run_charges where tenant_id = $1 and run_id = $2",
    )
    .bind(db.tenant)
    .bind(run.0)
    .fetch_one(&db.pool().await)
    .await
    .unwrap();
    assert_eq!(
        left, 0,
        "no orphan charge is left on a run that was never enqueued"
    );
    let reserved: String = sqlx::query_scalar(
        "select reserved_amount::text from governance.nodes where tenant_id = $1 and id = $2",
    )
    .bind(db.tenant)
    .bind(team)
    .fetch_one(&db.pool().await)
    .await
    .unwrap();
    assert_eq!(reserved, "0.000000", "its reservation is released");
}

/// What `submit_charged` checks a graph against (#55): an empty registry and the gateway
/// fixture's topology — chain `"c"` on model `"m"` — with `m` priced exactly when `priced`, so
/// the check sees what the worker's gateway prices. Leaked: a test's whole life is `'static`.
fn pricing(priced: bool) -> torii::cmd::run::Pricing<'static> {
    let pricing = priced.then(|| serde_json::json!({ "input_per_1k": 1.0, "output_per_1k": 1.0 }));
    let gateway: kernel::types::config::GatewayConfig = serde_json::from_value(serde_json::json!({
        "routers": { "r": { "url": "http://localhost" } },
        "models": { "m": {
            "id": "m", "provider": "r", "capabilities": ["text_chat"],
            "context_window": 8192, "max_output_tokens": 1024, "pricing": pricing
        } },
        "chains": { "c": {
            "id": "c", "capability": "text_chat",
            "models": [{ "model": "m", "router": "r", "priority": 1 }],
            "fallback_triggers": []
        } }
    }))
    .expect("the fixture gateway config parses");
    torii::cmd::run::Pricing {
        registry: Box::leak(Box::default()),
        gateway: Box::leak(Box::new(gateway)),
        source: "the e2e fixture gateway",
    }
}

/// The reserved amount on `node`, as Postgres renders it.
async fn node_reserved(db: &Db, node: uuid::Uuid) -> String {
    sqlx::query_scalar(
        "select reserved_amount::text from governance.nodes where tenant_id = $1 and id = $2",
    )
    .bind(db.tenant)
    .bind(node)
    .fetch_one(&db.pool().await)
    .await
    .unwrap()
}

/// How many rows `table` holds for `run` in `db`'s tenant.
async fn rows_for(db: &Db, table: &str, run: RunId) -> i64 {
    sqlx::query_scalar(&format!(
        "select count(*) from {table} where tenant_id = $1 and run_id = $2"
    ))
    .bind(db.tenant)
    .bind(run.0)
    .fetch_one(&db.pool().await)
    .await
    .unwrap()
}

/// G2-1 (wave B review, #55 × #49): on Postgres EVERY run is money-capped — its limit is the
/// issuer's headroom even without `--budget-usd` — so a graph whose chain has an unpriced model
/// must be refused UP FRONT, exactly as `--budget-usd` refuses it on the memory backend. Before,
/// the check read the operator's budget (no money cap without the flag), so the run was announced
/// and then failed mid-run as an "unpriced model call". Refused: nothing announced, no schedule
/// row, no charge row, and the issuer's reservation untouched.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_charged_submit_of_an_unpriced_chain_is_refused_up_front_without_budget_usd() {
    let Some(db) = Db::new().await else { return };
    let (user, team, _root) = capped_issuer(&db, "1").await;
    let charges = torii_core::run_budget::RunCharges::new(db.pool().await, db.tenant);
    let at = DateTime::<Utc>::from_timestamp(5_400_000, 0).unwrap();
    // Chain "c" lands on model "m", which declares no pricing.
    let (sched, calls) = fresh_metered_worker(&db, at, 1_500).await;
    let journal = PgJournal::new(db.pool().await, db.tenant);
    let run = RunId(uuid::Uuid::new_v4());
    let marker = run.0.to_string();
    let issuer = user.to_string();
    let charging = torii::cmd::run::Charging {
        charges: &charges,
        journal: &journal,
        user: Some(&issuer),
    };
    let announced = std::cell::Cell::new(false);
    let out = torii::cmd::run::submit_charged(
        Some(&charging),
        &sched,
        run,
        one_node_graph(&marker),
        orchestrator_core::RunBudget::default(),
        torii::cmd::run::StoreLifetime::Durable,
        &pricing(false),
        || announced.set(true),
    )
    .await;
    assert!(
        !announced.get(),
        "a run refused for an unpriced chain is never announced: {:?}",
        out.as_ref().map(|o| &o.text).map_err(|e| &e.message)
    );
    let err = out.expect_err("an unpriced chain under the issuer's cap is refused");
    assert!(
        err.message.starts_with("not submitted: ")
            && err.message.contains("chain \"c\"")
            && err.message.contains(": m")
            && err.message.contains("TORII_USER")
            && !err.message.contains("without --budget-usd"),
        "names the chain and model, and offers only a remedy that is true on Postgres: {}",
        err.message
    );
    assert_eq!(calls_for(&calls, &marker), 0, "no model was called");
    assert_eq!(
        rows_for(&db, "runs.scheduled_runs", run).await,
        0,
        "no run was scheduled"
    );
    assert_eq!(
        rows_for(&db, "runs.run_charges", run).await,
        0,
        "no charge is left behind"
    );
    assert_eq!(
        node_reserved(&db, team).await,
        "0.000000",
        "the issuer's reservation is unchanged"
    );
}

/// G2-3 (wave B review): a money-capped paused run with NO charge (here: submitted uncharged,
/// the way a run from before AG-13 was) cannot have its cap moved through the caps — its spend is
/// on no budget node. `run wake --budget-usd` refuses it as a precondition (exit 2, "not queued"),
/// not as an execution error, and writes nothing.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_raise_of_a_money_capped_run_with_no_charge_is_refused_as_a_precondition() {
    let Some(db) = Db::new().await else { return };
    let charges = torii_core::run_budget::RunCharges::new(db.pool().await, db.tenant);
    let run = RunId(uuid::Uuid::new_v4());
    let at = DateTime::<Utc>::from_timestamp(5_500_000, 0).unwrap();
    // $1.50 a call under a $1 cap: the run pauses at n2.
    let (sched, _calls) = fresh_priced_worker(&db, at, 1_500, 1.0).await;
    let submitted = torii::cmd::run::submit(
        &sched,
        run,
        two_node_graph(&run.0.to_string()),
        orchestrator_core::RunBudget {
            tokens: None,
            money: Some(orchestrator_core::MoneyBudget {
                total_micro_usd: 1_000_000,
            }),
        },
        torii::cmd::run::StoreLifetime::Durable,
        || {},
    )
    .await
    .expect("a money-paused run is not an error");
    assert!(submitted.text.starts_with("paused:"), "{}", submitted.text);
    assert_eq!(rows_for(&db, "runs.run_charges", run).await, 0, "uncharged");

    let store = PgSchedulerStore::new(db.pool().await, db.tenant);
    let journal = PgJournal::new(db.pool().await, db.tenant);
    let before = journal.load(run).await.unwrap().len();
    let charging = torii::cmd::run::Charging {
        charges: &charges,
        journal: &journal,
        user: None,
    };
    let queued_at = store.status(run).await.unwrap().unwrap().updated_at + Duration::seconds(600);
    let out = torii::cmd::run::wake_charged(
        Some(&charging),
        &store,
        &journal,
        run,
        queued_at,
        orchestrator_core::RunBudget {
            tokens: None,
            money: Some(orchestrator_core::MoneyBudget {
                total_micro_usd: torii::cmd::run::parse_budget_usd("2").unwrap(),
            }),
        },
    )
    .await
    .unwrap_or_else(|e| panic!("a run with no charge is a precondition, not an error: {e:?}"));
    assert_eq!(out.code, torii::errors::EXIT_PRECONDITION, "{}", out.text);
    assert!(out.text.starts_with("not queued"), "{}", out.text);
    let after = journal.load(run).await.unwrap();
    assert_eq!(after.len(), before, "nothing was journaled");
    assert_eq!(
        orchestrator::money_spend_of(&after).1,
        Some(1_000_000),
        "the cap is unmoved"
    );
    assert_eq!(
        store.status(run).await.unwrap().unwrap().status,
        RunStatus::Paused,
        "the run was not woken"
    );
}

/// A journal that delegates everything except a `MoneyBudgetRaised` append, which fails — a
/// `run wake --budget-usd` whose raise never reaches the journal, so the run's cap does not move.
struct FailsTheMoneyRaise(PgJournal);

#[async_trait::async_trait]
impl ExecutionJournal for FailsTheMoneyRaise {
    async fn append(
        &self,
        run: RunId,
        event: JournalEvent,
    ) -> Result<orchestrator_core::Seq, orchestrator_core::JournalError> {
        if matches!(event, JournalEvent::MoneyBudgetRaised { .. }) {
            return Err(orchestrator_core::JournalError::Backend(
                "connection reset by peer".into(),
            ));
        }
        self.0.append(run, event).await
    }
    async fn load(
        &self,
        run: RunId,
    ) -> Result<Vec<(orchestrator_core::Seq, JournalEvent)>, orchestrator_core::JournalError> {
        self.0.load(run).await
    }
}

/// A run charged to a user of a `hard`-capped $5 team with a $4 limit, paused at a signal gate
/// after one $1.50 call — so, once settled, it holds $2.50 of the team's reservation. Then
/// `run wake --budget-usd <usd>` on it, whose money raise FAILS to journal (the cap stays $4).
/// Returns the team's reserved amount afterwards.
async fn reserved_after_a_failed_cap_move(usd: &str, at: i64) -> String {
    let db = Db::new().await.expect("a database");
    let (user, team, _root) = capped_issuer(&db, "5").await;
    let charges = torii_core::run_budget::RunCharges::new(db.pool().await, db.tenant);
    let at = DateTime::<Utc>::from_timestamp(at, 0).unwrap();
    let (sched, _calls) = fresh_priced_worker(&db, at, 1_500, 1.0).await;
    let journal = PgJournal::new(db.pool().await, db.tenant);
    let run = RunId(uuid::Uuid::new_v4());
    let issuer = user.to_string();
    let charging = torii::cmd::run::Charging {
        charges: &charges,
        journal: &journal,
        user: Some(&issuer),
    };
    let money = |usd: &str| orchestrator_core::RunBudget {
        tokens: None,
        money: Some(orchestrator_core::MoneyBudget {
            total_micro_usd: torii::cmd::run::parse_budget_usd(usd).unwrap(),
        }),
    };
    let out = torii::cmd::run::submit_charged(
        Some(&charging),
        &sched,
        run,
        signal_graph(&run.0.to_string(), None),
        money("4"),
        torii::cmd::run::StoreLifetime::Durable,
        &pricing(true),
        || {},
    )
    .await
    .expect("paused at the gate");
    assert!(out.text.starts_with("paused:"), "{}", out.text);
    assert_eq!(
        orchestrator::money_spend_of(&journal.load(run).await.unwrap()),
        (1_500_000, Some(4_000_000))
    );
    assert_eq!(
        node_reserved(&db, team).await,
        "2.500000",
        "the $4 limit less the $1.50 spent"
    );

    let store = PgSchedulerStore::new(db.pool().await, db.tenant);
    let failing = FailsTheMoneyRaise(PgJournal::new(db.pool().await, db.tenant));
    let queued_at = store.status(run).await.unwrap().unwrap().updated_at + Duration::seconds(600);
    let out = torii::cmd::run::wake_charged(
        Some(&charging),
        &store,
        &failing,
        run,
        queued_at,
        money(usd),
    )
    .await;
    assert!(
        out.is_err(),
        "the failed raise is reported: {:?}",
        out.map(|o| o.text)
    );
    assert_eq!(
        orchestrator::money_spend_of(&journal.load(run).await.unwrap()).1,
        Some(4_000_000),
        "the cap in force is still $4"
    );
    node_reserved(&db, team).await
}

/// G2-4 (wave B review, introduced by G1): a LOWERING whose wake fails leaves the run at its old
/// cap, so its reservation must still cover that cap — releasing the difference before the new
/// cap is committed let the run over-commit the team by it.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_lowering_whose_wake_fails_keeps_the_reservation_its_cap_needs() {
    if db_url().is_none() {
        return;
    }
    assert_eq!(
        reserved_after_a_failed_cap_move("3", 5_600_000).await,
        "2.500000",
        "the run may still spend $4 − $1.50, so $2.50 stays reserved"
    );
}

/// G2-4: the symmetric raise — the increment reserved for a raise whose wake fails is given back,
/// rather than held (unusable by anyone) until the run ends.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
#[tokio::test]
async fn a_raise_whose_wake_fails_gives_its_increment_back() {
    if db_url().is_none() {
        return;
    }
    assert_eq!(
        reserved_after_a_failed_cap_move("4.5", 5_700_000).await,
        "2.500000",
        "the cap is still $4, so the $0.50 increment is released"
    );
}

/// G5-4 (wave B re-review): while another `run wake --budget-usd` of the same run holds its raise
/// lock, a second one is refused as a precondition (exit 2) and writes nothing — no increment
/// reserved, nothing journaled, the run not woken — so the two can never interleave.
#[cfg_attr(
    not(have_database_url),
    ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
)]
// Multi-threaded, as `torii`'s own `#[tokio::main]` is: a charge transaction dropped without a
// commit is rolled back by a task sqlx spawns, and `Db`'s drop blocks its thread on the tenant
// delete — on a one-thread runtime a failing assertion would hang here rather than report.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raise_while_another_raise_of_the_run_is_in_progress_is_refused_and_writes_nothing() {
    let Some(db) = Db::new().await else { return };
    let (user, team, _root) = capped_issuer(&db, "5").await;
    let charges = torii_core::run_budget::RunCharges::new(db.pool().await, db.tenant);
    let at = DateTime::<Utc>::from_timestamp(5_800_000, 0).unwrap();
    let (sched, _calls) = fresh_priced_worker(&db, at, 1_500, 1.0).await;
    let journal = PgJournal::new(db.pool().await, db.tenant);
    let run = RunId(uuid::Uuid::new_v4());
    let issuer = user.to_string();
    let charging = torii::cmd::run::Charging {
        charges: &charges,
        journal: &journal,
        user: Some(&issuer),
    };
    let money = |usd: &str| orchestrator_core::RunBudget {
        tokens: None,
        money: Some(orchestrator_core::MoneyBudget {
            total_micro_usd: torii::cmd::run::parse_budget_usd(usd).unwrap(),
        }),
    };
    let out = torii::cmd::run::submit_charged(
        Some(&charging),
        &sched,
        run,
        signal_graph(&run.0.to_string(), None),
        money("4"),
        torii::cmd::run::StoreLifetime::Durable,
        &pricing(true),
        || {},
    )
    .await
    .expect("paused at the gate");
    assert!(out.text.starts_with("paused:"), "{}", out.text);
    assert_eq!(node_reserved(&db, team).await, "2.500000");

    let store = PgSchedulerStore::new(db.pool().await, db.tenant);
    let before = journal.load(run).await.unwrap().len();
    let held = charges
        .try_lock_raise(run)
        .await
        .unwrap()
        .expect("the test takes the raise lock first");
    let queued_at = store.status(run).await.unwrap().unwrap().updated_at + Duration::seconds(600);
    let out = torii::cmd::run::wake_charged(
        Some(&charging),
        &store,
        &journal,
        run,
        queued_at,
        money("4.5"),
    )
    .await
    .unwrap_or_else(|e| panic!("a busy raise lock is a precondition, not an error: {e:?}"));
    assert_eq!(out.code, torii::errors::EXIT_PRECONDITION, "{}", out.text);
    assert!(
        out.text.starts_with("not queued")
            && out
                .text
                .contains("another raise of this run is in progress"),
        "{}",
        out.text
    );
    assert_eq!(
        journal.load(run).await.unwrap().len(),
        before,
        "nothing was journaled"
    );
    assert_eq!(
        node_reserved(&db, team).await,
        "2.500000",
        "no increment was reserved"
    );
    assert_eq!(
        store.status(run).await.unwrap().unwrap().status,
        RunStatus::Paused,
        "the run was not woken"
    );
    held.release().await.unwrap();
}

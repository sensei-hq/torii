//! `torii` — the operator control plane for the sensei orchestrator.
//!
//! This binary is deliberately thin: the clap surface plus `dispatch`. Every
//! command implementation lives in the `torii` LIBRARY (`src/lib.rs`) so an
//! integration test can call the real thing — see that module's docs.

use clap::{Parser, Subcommand};
use orchestrator_core::{Graph, RunId};
use std::path::PathBuf;
use torii::cmd::Outcome;
use torii::errors::CliError;
use torii::{boot, cmd};

#[derive(Parser)]
#[command(
    name = "torii",
    about = "Operator control plane for the sensei orchestrator",
    long_about = "Observe and intervene on runs, drive due wakes, and manage durable config.\n\n\
                  DATABASE_URL and TORII_TENANT (a tenant id or slug) must be set — env only, \
                  a flag would leak the password into `ps` — by every command but `config init \
                  --dir`, which only writes the built-in defaults to a directory. The gateway config is torii's \
                  catalog. `run submit` and `worker serve` additionally need \
                  TORII_FENCE_VERSION; with TORII_BACKEND=memory (no database) they take \
                  --gateway-config instead. `run submit` on Postgres also needs TORII_USER \
                  (your core.profiles id): the run is charged to that user's budget.\n\n\
                  Exit codes: 0 ok, 1 error (including a submitted run that actually executed \
                  and failed), 2 not-found, precondition-not-met, or a result that is complete \
                  enough to print but not the unqualified success you asked for (`run \
                  list-paused` with a run whose journal could not be folded; a `run submit` \
                  that pauses on TORII_BACKEND=memory, where nothing can resume it). Exit 1 puts a \
                  message on stderr and nothing on stdout; exit 2 always still prints its \
                  result. Note exit 2 is also clap's own usage-error code (a missing \
                  subcommand, an unknown flag), so it is not unique to a business-logic \
                  outcome — a script keying off it should also check stderr."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Observe and intervene on runs
    Run {
        #[command(subcommand)]
        action: RunAction,
    },
    /// Drive due wakes
    Worker {
        #[command(subcommand)]
        action: WorkerAction,
    },
    /// Manage the durable registry config
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Subcommand)]
enum RunAction {
    /// Submit a graph and drive it (blocks until it pauses or finishes). A pause exits 0 on
    /// Postgres, where a worker or an answer finishes it, and 2 on TORII_BACKEND=memory, where
    /// nothing can resume it
    Submit {
        #[arg(long)]
        graph: PathBuf,
        #[arg(long)]
        run_id: Option<String>,
        /// The gateway config file — ONLY with TORII_BACKEND=memory. On the Postgres backend
        /// the gateway config is torii's catalog (the same one the API uses).
        #[arg(long)]
        gateway_config: Option<PathBuf>,
        #[arg(long)]
        workspace_root: Option<PathBuf>,
        /// Stop this run once it has spent this many tokens, and pause it durably so
        /// you can raise the cap with `run wake --budget-tokens N`.
        ///
        /// Not a hard ceiling. Each chat call is capped at what the remaining budget
        /// affords, so the run can still exceed the number by however much its input
        /// estimate was too low — bounded and biased toward refusing early, not zero.
        ///
        /// A run can also PAUSE BEFORE reaching the cap: when what is left cannot buy a
        /// reply worth the input tokens, it stops rather than paying for a truncated
        /// one, and says by how much the cap must rise. A cap under 256 tokens is
        /// refused outright for the same reason: below that no chat call can be
        /// dispatched whatever the prompt.
        ///
        /// Omit it and the run has no token cap. That does not make it uncapped: on
        /// Postgres every run carries a money cap (see --budget-usd), and a run with
        /// any cap runs its model calls one at a time, so a wide fan-out is slower.
        /// Only a TORII_BACKEND=memory run with neither flag keeps full fan-out.
        #[arg(long, value_parser = cmd::run::parse_budget_tokens)]
        budget_tokens: Option<u64>,
        /// Cap this run's MONEY spend, in US dollars (e.g. 5 or 0.25; at most 6 decimal
        /// places — a cap is kept in whole micro-dollars, and finer is refused, not rounded).
        ///
        /// On Postgres every run is charged to TORII_USER, and its money limit is that user's
        /// headroom under torii's caps — the tightest hard cap over their own unit, their
        /// groups and every unit above them. This flag may only LOWER that limit: a value
        /// above the headroom is refused and nothing is submitted. Omitted, the limit is the
        /// headroom. What the run spends is recorded on those budget nodes. With
        /// TORII_BACKEND=memory there are no caps and this flag alone is the cap.
        ///
        /// TORII_USER is asserted by the operator, not authenticated: the CLI only checks
        /// that it names a profile in the tenant, so naming another profile charges that
        /// profile's caps. That grants nothing the CLI's database credential cannot already
        /// do (it can write budget nodes directly), but it is for trusted operators only
        /// until torii#47 binds the issuer to an authenticated principal.
        ///
        /// Ledgered from the cost the gateway prices each call at, so every model on a chain
        /// this run can use must declare pricing (an explicit zero for a free or local model):
        /// a graph that can reach an unpriced one is refused before it is submitted, naming the
        /// chain and the model — on Postgres with or without this flag, since every run there
        /// is capped. Independent of --budget-tokens;
        /// give either, both or neither. Spend is shown by `run status`, and a run that stops
        /// at its cap is raised with `run wake --budget-usd`, which moves a money cap and
        /// never introduces one: on Postgres every run is submitted with one, but a
        /// TORII_BACKEND=memory run submitted without this flag has none to move.
        #[arg(long, value_parser = cmd::run::parse_budget_usd)]
        budget_usd: Option<u64>,
    },
    /// Show one run's schedule record
    Status {
        run_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Show a run's node outputs — what it produced, not its schedule
    ///
    /// One row per node: its state (completed, failed, skipped), where its output is stored
    /// (`inline`, or `cas <digest> <size>B` when it was big enough for the content store, in
    /// which case it is read back from there), and the output itself — capped to one line here;
    /// `--node <id>` prints one node's output whole. A failed node shows its error instead.
    /// Outputs and errors are redacted, as `run status` redacts a reason.
    ///
    /// Exit 0 for a completed run whose outputs all read back. A run that has not completed
    /// still prints what it has produced so far (as of its last round checkpoint) at exit 2,
    /// and so does a run with an output the content store could not return. An unknown run or
    /// node is exit 2 (`null` under --json).
    Results {
        run_id: String,
        /// One node's result, its output printed whole.
        #[arg(long)]
        node: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List every run awaiting a wake, and any node awaiting a signal
    ///
    /// One journal is folded per PAUSED run, to name the nodes awaiting a signal. A run
    /// whose journal cannot be folded — a durable `format_version` bumped by a newer
    /// binary is the realistic case — does not hide the rest of the fleet: its awaiting
    /// column reads `unknown: <error>` (`awaiting_error` under --json) and every other run
    /// is still listed, at exit 2.
    ListPaused {
        #[arg(long)]
        json: bool,
    },
    /// Deliver a decision to a node that is waiting for one (`AwaitSignal`)
    ///
    /// This is human-IN-the-loop: `wake` resumes a run, this ANSWERS it. The payload is
    /// journaled durably, folded as the node's output, and flows into downstream nodes
    /// and model prompts.
    ///
    /// A SIGNAL IS NOT A CREDENTIAL CHANNEL — the credential broker is. Do not paste an
    /// API key, token or password here: it would land in durable storage and in a model
    /// prompt. Secret-shaped text is redacted before it is journaled, but that is a
    /// best-effort scrub by shape, not a safe place to put a secret.
    ///
    /// Reports the effect it achieved, read back after the write and ordered by journal
    /// position: `signalled` when the answer is durable and either the run is queued for
    /// the next tick or a drive already in flight read it and completed the node;
    /// `not delivered` (exit 2) when nothing was written; and `not read` (exit 2) when the
    /// answer IS durable but the node had already terminated — never "not delivered",
    /// which would send you looking for a write that already happened.
    #[command(group(
        clap::ArgGroup::new("payload_src").required(true).multiple(false)
    ))]
    Signal {
        run_id: String,
        /// The awaiting node's id — `torii run list-paused` names it.
        #[arg(long)]
        node: String,
        /// The decision, as JSON, e.g. '{"decision":"approved"}'. Max 4096 bytes as
        /// stored — redaction replaces secret-shaped text with the longer literal
        /// `[REDACTED]` and the journal's `jsonb` column expands numbers, so a payload can
        /// cross the limit on the way to the journal.
        ///
        /// This is argv: it is visible to `ps`, to your shell history and to a CI job's
        /// command echo, none of which redaction can reach. For anything you would rather
        /// not have on a command line, use --payload-file.
        //
        // Taken as a raw `String` and parsed in `dispatch`, NOT through a clap
        // `value_parser` like every other flag in this file. clap wraps a value_parser
        // failure as `error: invalid value '<THE VALUE>' for '--payload …': <message>` —
        // it echoes the offending value itself, which no per-arg setting suppresses. That
        // defeats `parse_payload`'s deliberate non-echo entirely, and this is the one flag
        // an operator might paste a credential into (typing a token bare is not valid
        // JSON, so the parse failure is exactly the path that would print it). Parsing in
        // `dispatch` keeps the whole message torii's to compose. It still happens before
        // any connection — the property that matters — exactly as `parse_run_id` does.
        #[arg(long, group = "payload_src")]
        payload: Option<String>,
        /// Read the decision from a file instead of the command line.
        ///
        /// The same JSON, and the same cap — but the value never becomes an argv entry, so
        /// it cannot be read out of `ps`, `/proc/<pid>/cmdline`, a shell history file or a
        /// CI job's command echo. `DATABASE_URL` is environment-only for this same reason.
        /// A signal is still NOT a credential channel; this only closes the sink that
        /// redaction cannot.
        #[arg(long, group = "payload_src", value_name = "PATH")]
        payload_file: Option<std::path::PathBuf>,
    },
    /// Decide a gate — a `HumanGate` or a `Loop`'s human gate
    ///
    /// The typed counterpart to `run signal`. A gate declares a menu, and this picks one
    /// of it; `run signal` delivers arbitrary JSON to an `AwaitSignal` and is refused on
    /// either gate kind. The menu is read from the journal — what the human was actually
    /// shown — not from the graph, so an undeclared option is refused here rather than
    /// terminally failing the node.
    ///
    /// TWO KINDS, ONE VERB. `list-paused` labels them `gate:` and `loop gate:`, and both
    /// take this command. A `HumanGate` is an authored node whose options each carry an
    /// outcome — complete the node, or fail it and cascade. A `Loop`'s human gate is asked
    /// at a SYNTHESIZED path (`<loop>/<iteration>/__gate__`) that exists in no graph, and
    /// its options instead decide whether the loop runs another iteration — so `list-paused`
    /// is the only place to discover one, and its row carries the question as well as the
    /// menu.
    ///
    /// `--as` records WHO decided. It is ATTRIBUTION, NOT AUTHENTICATION: it is whatever
    /// string you supply (defaulting to $USER), so it answers "who claimed to decide".
    /// Anyone who can reach the database can write any actor.
    ///
    /// `--note` and `--reason` are argv, so they are visible to `ps`, your shell history
    /// and any CI job's command echo. Secret-shaped text is redacted before it is
    /// journaled, but that is a best-effort scrub by shape — a decision note is not a
    /// credential channel.
    ///
    /// A LOOP GATE RECORDS NO NOTE. Its journal row has no note field, so `--note` is
    /// REFUSED rather than silently dropped — and `reject`, which always carries one as
    /// `--reason`, is refused with it. Use `decide --option <name>` on that kind, and put
    /// the reasoning wherever the loop's own output goes.
    //
    // The loop-gate paragraphs are not decoration: `list-paused` prints `loop gate:` rows
    // and this help is the only place a row label maps to a verb. Left unswept, an operator
    // reading this group's one-liner ("Decide a `HumanGate`") beside `run agent`'s ("a role
    // the registry says a person fills") guesses the agent verb — which is the one command
    // a loop gate refuses. Guarded by `cli.rs::gate_help_names_the_loop_gate_it_can_now_
    // decide`, on BOTH this group help and `decide --help` (the two surfaces an operator
    // may arrive at), in the shape `agent_help_names_the_question_list_paused_now_shows`
    // established for exactly this recurring drift. That guard reads the BUILT binary's
    // stdout — the sweep was missed by reading source, and found by running `--help`.
    Gate {
        // The enum and its verb→option mapping live in the LIBRARY (`cmd::gate`), not
        // here: this binary has no test module, and while the mapping sat in `dispatch`
        // below, swapping the `approve` and `reject` literals left every test in the crate
        // green — see `cmd::gate::each_verb_maps_to_the_option_that_names_it`.
        #[command(subcommand)]
        action: cmd::gate::GateAction,
    },
    /// Answer a human-backed `Agent` — a role the registry says a person fills
    ///
    /// FOUR WAITING KINDS, THREE VERBS. `run signal` delivers arbitrary JSON to an
    /// `AwaitSignal`; `run gate` picks a named option, and serves BOTH gate kinds (an
    /// authored `HumanGate` and a `Loop`'s human gate, which `list-paused` labels
    /// `loop gate:`); and this delivers FREE TEXT to an `Agent` node whose role is answered
    /// by a person instead of a model. Every verb refuses the kinds it does not serve and
    /// names the one that would work, so a wrong guess costs a retype and never a durable
    /// row nothing will read.
    //
    // The count is spelled out because it went stale silently: this paragraph said "the
    // third waiting kind … each of the three" through the commit that added the fourth and
    // gave THIS command a fourth refusal arm. An operator who counts three concludes the
    // matrix is closed and that a `loop gate:` row must be one of the three they know.
    // `cli.rs::agent_help_does_not_enumerate_the_waiting_kinds_as_three` keys on the stale
    // enumeration itself, because that is the thing that rots.
    ///
    /// The answer becomes the node's OUTPUT under the same `text` key a model-backed agent
    /// produces — so it flows into downstream nodes and model prompts exactly as a model's
    /// answer would, and a `Branch` reading that key cannot tell the difference.
    ///
    /// The node is validated from the JOURNAL — the `AgentAwaited` this node published is
    /// the whole evidence a human was asked anything, so an answer to a node that never
    /// asked is refused before anything is written. `torii run list-paused` lists the nodes
    /// that are waiting AND the question each one asked, which is how you discover both
    /// without reading the graph.
    //
    // That sentence was deliberately weaker until the listing caught up: an earlier draft
    // promised the question at a time when `render::AwaitingNode` was `{node, deadline,
    // options}` and `cmd::run::awaiting_nodes` never read `AgentAwaited.prompt`. It is
    // accurate now — the field, the fold and the `agent:` cell all exist — and
    // `cli.rs`'s `agent_help_names_the_question_list_paused_now_shows` is the guard that
    // keeps the two from drifting apart in either direction.
    ///
    /// `--as` records WHO answered. It is ATTRIBUTION, NOT AUTHENTICATION: it is whatever
    /// string you supply (defaulting to $USER), so it answers "who claimed to answer".
    /// Anyone who can reach the database can write any actor — and unlike `run gate`'s,
    /// this one is folded into the node's OUTPUT and travels with it.
    ///
    /// AN ANSWER IS NOT A CREDENTIAL CHANNEL — the credential broker is. Secret-shaped text
    /// is redacted before it is journaled, but that is a best-effort scrub by shape.
    Agent {
        // The enum lives in the LIBRARY (`cmd::human`), not here: this binary has no test
        // module, so anything that sits in it is asserted by nothing at any layer — the
        // lesson `cmd::gate::GateAction` records.
        #[command(subcommand)]
        action: cmd::human::AgentAction,
    },
    /// Approve or reject a confirm-before-run tool call an agent is waiting on
    ///
    /// An agent whose definition lists a tool under `confirm_tools` pauses before each call
    /// of it until a person decides. `list-paused` and `status` show every pending call on a
    /// `tool:` row — the node, the tool, the (redacted) arguments, the deadline, and the
    /// call's id, which is what `--call` takes. One node can have several pending calls; each
    /// is decided on its own.
    ///
    /// An approval runs the tool on the next worker tick; a rejection — or the deadline
    /// passing — tells the model `not_confirmed` and the agent carries on. `--note` is
    /// recorded for the audit and never shown to the model. `--as` is ATTRIBUTION, NOT
    /// AUTHENTICATION; who may approve is not enforced here (torii#47).
    Tool {
        // In the LIBRARY (`cmd::tool`), for the reason `cmd::gate::GateAction` records.
        #[command(subcommand)]
        action: cmd::tool::ToolAction,
    },
    /// Cancel a non-terminal run so it is never woken
    Cancel { run_id: String },
    /// Queue a paused run for the next worker tick
    Wake {
        run_id: String,
        /// Raise (or lower) the run's token cap before waking it — the way to restart
        /// a run that stopped at its budget. Lowering it below what the run has
        /// already spent is legitimate, and halts the run at its next model call.
        /// Must be at least 256 whichever direction you move it: under that, no chat
        /// call can be dispatched whatever the prompt, so the parser refuses it here
        /// rather than letting the run pause again immediately.
        //
        // Recorded as `BudgetRaised` BEFORE the wake is queued; see `cmd::run::wake`'s
        // doc comment for why that order is load-bearing.
        #[arg(long, value_parser = cmd::run::parse_budget_tokens)]
        budget_tokens: Option<u64>,
        /// Move the run's MONEY cap, in US dollars, before waking it — the way to restart a
        /// run that stopped at its money budget. Lowering it below what the run has spent
        /// halts the run at its next model call.
        ///
        /// It moves an existing money cap and can never introduce one (spend is only
        /// counted while a cap is in force, so a cap added now would be weighed against
        /// spend it never saw). On TORII_BACKEND=memory a run submitted without --budget-usd
        /// has no money cap, so this is REFUSED there and nothing is written. On Postgres
        /// every run is submitted with a money cap, so the raise goes to the cap check
        /// below; only a run submitted before torii applied caps to runs (AG-13) can lack
        /// one — refused the same way — or have one but no budget charge, which is refused
        /// as a precondition (exit 2), nothing written.
        ///
        /// On Postgres a raise goes through the cap check the run was submitted under: what
        /// the run may still spend (the new cap less its spend) must fit the headroom left on
        /// the budget nodes it is charged to — the submitting TORII_USER's. Past it the raise
        /// is refused and nothing is written; lowering is always allowed.
        //
        // Recorded as `MoneyBudgetRaised` BEFORE the wake is queued, like `BudgetRaised`.
        #[arg(long, value_parser = cmd::run::parse_budget_usd)]
        budget_usd: Option<u64>,
    },
    /// Delete terminal run records (completed/failed/cancelled) older than a window
    ///
    /// Paused and waking runs are NEVER eligible, at any age. On Postgres neither is a
    /// terminal run whose budget charge is still open (its final spend not recorded yet):
    /// prune keeps it, says how many it kept, and a later prune removes it.
    Prune {
        /// Retention window, e.g. 30d, 12h, 90m. No default: the policy is the
        /// operator's to state, not this command's to assume.
        #[arg(long, value_parser = cmd::run::parse_retention)]
        older_than: chrono::Duration,
        /// Delete without confirmation
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum WorkerAction {
    /// Poll for due wakes and drive them
    Serve {
        #[arg(long, default_value = "5s", value_parser = cmd::worker::parse_interval)]
        interval: std::time::Duration,
        /// Run exactly one tick and exit (cron-friendly)
        #[arg(long)]
        once: bool,
        /// The gateway config file — ONLY with TORII_BACKEND=memory. On the Postgres backend
        /// the gateway config is torii's catalog (the same one the API uses).
        #[arg(long)]
        gateway_config: Option<PathBuf>,
        #[arg(long)]
        workspace_root: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Show the durable config generation
    Version {
        #[arg(long)]
        json: bool,
    },
    /// Print the live registry as JSON, with the generation it is at
    Show,
    /// Write the live registry as the directory `config push` reads (a pull then a push of it
    /// changes nothing)
    Pull {
        dir: PathBuf,
        /// Pull into a non-empty directory: replaces the files a push reads there
        /// (agents/*.md, skills/*.md, tools/*.json, chains.json, grants.json) and leaves
        /// anything else alone
        #[arg(long)]
        force: bool,
    },
    /// Start from the built-in defaults: a planner (with the discovery tools), role agents,
    /// keyword-gated skills and chain bindings onto the seeded catalog
    ///
    /// `--dir <d>` writes them into a directory for you to edit and then `config push` — no
    /// database needed. A missing directory is created; a non-empty one is refused (exit 2,
    /// nothing written) unless --force, which replaces only the files a push reads there.
    ///
    /// `--push` pushes them as they ship, exactly as `config push` would a directory holding
    /// them: replace-all, checked against torii's catalog, and asking before it removes
    /// anything or advances the generation under paused runs (--yes skips both prompts).
    #[command(group(
        clap::ArgGroup::new("destination").required(true).multiple(false).args(["dir", "push"])
    ))]
    Init {
        /// Write the defaults into this directory
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Push the defaults straight to the durable config
        #[arg(long)]
        push: bool,
        /// With --dir: write into a non-empty directory, replacing the files a push reads
        /// there (agents/*.md, skills/*.md, tools/*.json, chains.json, grants.json)
        #[arg(long, requires = "dir")]
        force: bool,
        /// With --push: apply without confirmation even when entities are removed
        #[arg(long, requires = "push")]
        yes: bool,
    },
    /// Replace the durable config from a directory and advance the generation
    Push {
        dir: PathBuf,
        /// The gateway config file to check every chain id against — ONLY with
        /// TORII_BACKEND=memory. On the Postgres backend the push is always checked against
        /// torii's catalog (the same one the API uses) and this flag is refused.
        #[arg(long)]
        gateway_config: Option<PathBuf>,
        /// Apply without confirmation even when entities are removed
        #[arg(long)]
        yes: bool,
    },
}

fn parse_run_id(s: &str) -> Result<RunId, CliError> {
    uuid::Uuid::parse_str(s)
        .map(RunId)
        .map_err(|e| CliError::error(format!("invalid run id {s:?}: {e}")))
}

/// Wait for either SIGINT or, on unix, SIGTERM — the graceful-shutdown signal every
/// `docker stop` and rolling deploy sends. Without racing SIGTERM in too, `worker
/// serve`'s documented "let the in-flight tick finish, then exit cleanly" behavior
/// is unreachable in the only deployment shape torii targets: SIGTERM's POSIX
/// default disposition kills the process immediately (no output, no grace period),
/// because nothing has installed a handler for it. This is not a correctness bug —
/// the scheduler's lease reclaim makes an abrupt kill safe by construction — but an
/// abrupt kill still strands whatever run was mid-tick for up to the lease duration.
///
/// Returns a `watch::Receiver<u64>` — a LEVEL, not a one-shot event — whose value
/// this function's background task increments once per received signal. That is
/// what lets `serve` distinguish a first signal (finish the in-flight tick, then
/// exit) from a second (abandon it): a plain one-shot `Future` can, by
/// construction, only ever fire once, so a signal arriving while a tick is in
/// flight would be consumed and discarded with no way to tell "one" from "two or
/// more" — which is exactly the false claim this fixes (see `cmd::worker::serve`'s
/// doc comment for the full reasoning, including why a `watch` value beats
/// `Notify`'s single-permit coalescing here).
///
/// SIGTERM registration happens eagerly here (before `serve`'s loop starts) and its
/// failure is surfaced loudly rather than swallowed: `signal()` can fail for a
/// reachable reason (e.g. the process has already exhausted its signal-handling
/// slots), and this crate's error discipline is to never flatten a loud failure
/// into silence. `ctrl_c()`'s own await-time failure is left exactly as before
/// (discarded) — that path was never surfaced pre-fix and changing it is out of
/// scope here.
#[cfg(unix)]
fn shutdown_signal() -> Result<tokio::sync::watch::Receiver<u64>, CliError> {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| CliError::error(format!("cannot install a SIGTERM handler: {e}")))?;
    let (tx, rx) = tokio::sync::watch::channel(0u64);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            tx.send_modify(|n| *n += 1);
            // Nobody left to observe further signals (`serve` already returned) —
            // stop looping rather than holding the signal handlers open forever.
            if tx.is_closed() {
                return;
            }
        }
    });
    Ok(rx)
}

/// Non-unix fallback: `tokio::signal::unix` does not exist off unix, and there is
/// no portable SIGTERM equivalent, so SIGINT (`ctrl_c`) is all that's available.
#[cfg(not(unix))]
fn shutdown_signal() -> Result<tokio::sync::watch::Receiver<u64>, CliError> {
    let (tx, rx) = tokio::sync::watch::channel(0u64);
    tokio::spawn(async move {
        loop {
            let _ = tokio::signal::ctrl_c().await;
            tx.send_modify(|n| *n += 1);
            if tx.is_closed() {
                return;
            }
        }
    });
    Ok(rx)
}

/// `ExitCode` rather than `std::process::exit`: `process::exit` skips destructors
/// and any buffered-but-unflushed output. It was safe here only incidentally
/// (`ensure_newline` guarantees a trailing newline and `Stdout` is line-buffered,
/// so nothing was ever actually left unflushed) — `ExitCode` is the robust idiom
/// and costs nothing. Exit codes are always 0/1/2 (see `errors::EXIT_*`), so the
/// `as u8` cast is exact, never a truncation.
#[tokio::main]
async fn main() -> std::process::ExitCode {
    boot::init_tracing();
    let cli = Cli::parse();
    match dispatch(cli).await {
        Ok(out) => {
            print!("{}", ensure_newline(&out.text));
            std::process::ExitCode::from(out.code as u8)
        }
        Err(e) => {
            eprintln!("torii: {}", e.message);
            std::process::ExitCode::from(e.code as u8)
        }
    }
}

fn ensure_newline(s: &str) -> String {
    if s.ends_with('\n') || s.is_empty() {
        s.to_string()
    } else {
        format!("{s}\n")
    }
}

async fn dispatch(cli: Cli) -> Result<Outcome, CliError> {
    // A command that touches no store is answered BEFORE the environment is read: `env_config`
    // refuses a missing DATABASE_URL / TORII_TENANT, and `config init --dir` is a local file
    // operation over defaults compiled into the binary (SP-REG-1 D9).
    if let Command::Config {
        action:
            ConfigAction::Init {
                dir: Some(dir),
                force,
                ..
            },
    } = &cli.command
    {
        return cmd::config::init_dir(dir, *force);
    }
    let env = boot::env_config()?;
    match cli.command {
        Command::Run { action } => match action {
            RunAction::Status { run_id, json } => {
                // Parse BEFORE connecting (pure, no network): an invalid run id is
                // the most likely operator typo, and sqlx retries a refused
                // connection silently for the whole pool-acquire timeout, so
                // connecting first would make a bad uuid take ~30s to reject.
                let run = parse_run_id(&run_id)?;
                let d = boot::light(&env).await?;
                cmd::run::status(
                    d.scheduler_store.as_ref(),
                    d.wake_attempts.as_ref(),
                    d.journal.as_ref(),
                    run,
                    json,
                )
                .await
            }
            RunAction::Results { run_id, node, json } => {
                // Parse BEFORE connecting, as `status` does.
                let run = parse_run_id(&run_id)?;
                // LIGHT tier: the scheduler store, the journal and the CAS — no gateway config,
                // no model credentials.
                let d = boot::light(&env).await?;
                let node = node.map(orchestrator_core::NodeId);
                cmd::results::results(
                    d.scheduler_store.as_ref(),
                    d.journal.as_ref(),
                    d.content.as_ref(),
                    run,
                    node.as_ref(),
                    json,
                )
                .await
            }
            RunAction::ListPaused { json } => {
                let d = boot::light(&env).await?;
                // SP-6 s1: the journal is where `SignalAwaited` lives — the scheduler row
                // is run-level and cannot name the awaiting node.
                cmd::run::list_paused(d.scheduler_store.as_ref(), d.journal.as_ref(), json).await
            }
            RunAction::Signal {
                run_id,
                node,
                payload,
                payload_file,
            } => {
                // Parse BEFORE connecting, same as `status`: an invalid run id is the
                // likeliest operator typo and sqlx would otherwise retry a refused
                // connection for the whole pool-acquire timeout first. The payload is
                // parsed here too — see its `#[arg]` comment for why it is not a clap
                // `value_parser` — so an unparseable or over-limit payload also costs no
                // connection, and its message stays free of the pasted value.
                let run = parse_run_id(&run_id)?;
                // Exactly one source: clap's `payload_src` group makes that a parse error,
                // so the `unwrap_or_default` below is unreachable rather than a silent
                // empty payload.
                let raw = match (payload, payload_file) {
                    (Some(inline), _) => inline,
                    (None, Some(path)) => std::fs::read_to_string(&path).map_err(|e| {
                        // The PATH is echoed (an operator typo is the whole point of this
                        // message) but never anything read from it.
                        CliError::error(format!(
                            "--payload-file {}: {e}. The file holds the decision as JSON, \
                             e.g. {{\"decision\":\"approved\"}}.",
                            path.display()
                        ))
                    })?,
                    (None, None) => String::new(),
                };
                let payload = cmd::run::parse_payload(raw.trim()).map_err(CliError::error)?;
                // LIGHT tier: delivering a decision needs the scheduler store and the
                // journal, nothing else. An operator must be able to answer a waiting run
                // from a box with no gateway config and no model credentials.
                let d = boot::light(&env).await?;
                // AG-10 (#47): authorized delivery — the decider is validated and
                // checked against the node's approver list / the run's issuer
                // before anything is journaled.
                let (by, authorizer) =
                    boot::answer_identity(&d, &cmd::gate::actor_or_user("")).await?;
                let graph = boot::load_run_graph(&d, run).await;
                let authz = cmd::gate::AnswerAuthz {
                    by: &by,
                    authorizer: authorizer
                        .as_ref()
                        .map(|a| &**a as &(dyn orchestrator_core::Authorizer + '_)),
                    graph: graph.as_ref(),
                };
                cmd::run::signal_authorized(
                    d.scheduler_store.as_ref(),
                    d.journal.as_ref(),
                    run,
                    orchestrator_core::NodeId(node),
                    payload,
                    chrono::Utc::now(),
                    authz,
                )
                .await
            }
            RunAction::Gate { action } => {
                // The three verbs differ only in how the option and note are SOURCED, so
                // they are normalised to one shape and there is exactly one call to
                // `decide` — a second dispatch arm per verb would be three places for the
                // argument order to be got wrong. The normalisation itself lives in the
                // LIBRARY (`cmd::gate::decision_of`) because this binary has no test
                // module: while it sat inline here, swapping the `approve` and `reject`
                // literals left the whole crate green, and `gate reject` would have
                // shipped the release it was refusing.
                let d0 = cmd::gate::decision_of(action);
                // Parse BEFORE connecting, same as `status` and `signal`: an invalid run
                // id is the likeliest operator typo and sqlx would otherwise retry a
                // refused connection for the whole pool-acquire timeout first.
                let run = parse_run_id(&d0.run_id)?;
                let actor = cmd::gate::actor_or_user(&d0.actor);
                // LIGHT tier: deciding a gate needs the scheduler store and the journal,
                // nothing else. An operator must be able to answer a waiting run from a
                // box with no gateway config and no model credentials.
                let d = boot::light(&env).await?;
                // AG-10 (#47): authorized decision (see the signal arm).
                let (by, authorizer) = boot::answer_identity(&d, &actor).await?;
                let graph = boot::load_run_graph(&d, run).await;
                let authz = cmd::gate::AnswerAuthz {
                    by: &by,
                    authorizer: authorizer
                        .as_ref()
                        .map(|a| &**a as &(dyn orchestrator_core::Authorizer + '_)),
                    graph: graph.as_ref(),
                };
                cmd::gate::decide_authorized(
                    d.scheduler_store.as_ref(),
                    d.journal.as_ref(),
                    run,
                    orchestrator_core::NodeId(d0.node),
                    &d0.option,
                    &actor,
                    d0.note.as_deref(),
                    chrono::Utc::now(),
                    authz,
                )
                .await
            }
            RunAction::Agent { action } => {
                // The `--text`/`--text-file` sourcing lives in the LIBRARY
                // (`cmd::human::answer_args`) rather than inline here, so the file read —
                // the half with a failure mode and a disclosure rule — is testable at all.
                let a = cmd::human::answer_args(action)?;
                // Parse BEFORE connecting, same as `status`, `signal` and `gate`: an invalid
                // run id is the likeliest operator typo and sqlx would otherwise retry a
                // refused connection for the whole pool-acquire timeout first.
                let run = parse_run_id(&a.run_id)?;
                // `cmd::gate`'s resolver, not a second `$USER` fallback: one definition of
                // "who answered" across both human-facing verbs.
                let actor = cmd::gate::actor_or_user(&a.actor);
                // LIGHT tier: answering needs the scheduler store and the journal, nothing
                // else. An operator must be able to answer a waiting run from a box with no
                // gateway config and no model credentials.
                let d = boot::light(&env).await?;
                // AG-10 (#47): authorized answer (see the signal arm).
                let (by, authorizer) = boot::answer_identity(&d, &actor).await?;
                let graph = boot::load_run_graph(&d, run).await;
                let authz = cmd::gate::AnswerAuthz {
                    by: &by,
                    authorizer: authorizer
                        .as_ref()
                        .map(|a| &**a as &(dyn orchestrator_core::Authorizer + '_)),
                    graph: graph.as_ref(),
                };
                cmd::human::answer_authorized(
                    d.scheduler_store.as_ref(),
                    d.journal.as_ref(),
                    run,
                    orchestrator_core::NodeId(a.node),
                    &a.text,
                    &actor,
                    chrono::Utc::now(),
                    authz,
                )
                .await
            }
            RunAction::Tool { action } => {
                // One normalised shape and exactly ONE call to `decide`, as `run gate` does.
                let d0 = cmd::tool::tool_decision_of(action);
                // Parse BEFORE connecting, like every other run-id verb.
                let run = parse_run_id(&d0.run_id)?;
                // LIGHT tier: the scheduler store and the journal, nothing else.
                let d = boot::light(&env).await?;
                cmd::tool::decide(
                    d.scheduler_store.as_ref(),
                    d.journal.as_ref(),
                    run,
                    &d0.call,
                    d0.node.map(orchestrator_core::NodeId),
                    d0.approved,
                    &d0.actor,
                    d0.note.as_deref(),
                    chrono::Utc::now(),
                )
                .await
            }
            RunAction::Cancel { run_id } => {
                let run = parse_run_id(&run_id)?;
                let d = boot::light(&env).await?;
                // The charge is settled here, not by a later worker tick (see `cmd::run::cancel`).
                cmd::run::cancel(d.charging(None).as_ref(), d.scheduler_store.as_ref(), run).await
            }
            RunAction::Wake {
                run_id,
                budget_tokens,
                budget_usd,
            } => {
                let run = parse_run_id(&run_id)?;
                let d = boot::light(&env).await?;
                let now = chrono::Utc::now();
                let budget = orchestrator_core::RunBudget {
                    tokens: budget_tokens
                        .map(|total_tokens| orchestrator_core::TokenBudget { total_tokens }),
                    money: budget_usd
                        .map(|total_micro_usd| orchestrator_core::MoneyBudget { total_micro_usd }),
                };
                // AG-13: a money raise is checked against the caps the run is charged to.
                cmd::run::wake_charged(
                    d.charging(None).as_ref(),
                    d.scheduler_store.as_ref(),
                    d.journal.as_ref(),
                    run,
                    now,
                    budget,
                )
                .await
            }
            RunAction::Prune { older_than, yes } => {
                let d = boot::light(&env).await?;
                // Same confirmation discipline as `config push`, and for the same reason:
                // this is an unrecoverable durable delete. `interactive_confirm` refuses on
                // EOF, so a non-interactive invocation (cron, `< /dev/null`) declines
                // rather than proceeding — `--yes` is the only way to script it.
                let mut confirm = |text: &str| {
                    cmd::config::interactive_confirm(
                        text,
                        &mut std::io::stdin().lock(),
                        &mut std::io::stderr(),
                    )
                };
                cmd::run::prune(
                    d.scheduler_store.as_ref(),
                    d.charges.as_ref(),
                    older_than,
                    chrono::Utc::now(),
                    yes,
                    &mut confirm,
                )
                .await
            }
            RunAction::Submit {
                graph,
                run_id,
                gateway_config,
                workspace_root,
                budget_tokens,
                budget_usd,
            } => {
                let run = match run_id {
                    Some(s) => parse_run_id(&s)?,
                    None => RunId(uuid::Uuid::new_v4()),
                };
                let raw = std::fs::read_to_string(&graph).map_err(|e| {
                    CliError::error(format!("cannot read {}: {e}", graph.display()))
                })?;
                let g: Graph = serde_json::from_str(&raw).map_err(|e| {
                    CliError::error(format!("{} is not a valid graph: {e}", graph.display()))
                })?;
                let boot::HeavyDeps {
                    light,
                    scheduler,
                    events,
                    registry,
                    gateway_pricing,
                    gateway_source,
                    ..
                } = boot::heavy(&env, gateway_config.as_deref(), workspace_root.as_deref()).await?;
                let budget = orchestrator_core::RunBudget {
                    tokens: budget_tokens
                        .map(|total_tokens| orchestrator_core::TokenBudget { total_tokens }),
                    money: budget_usd
                        .map(|total_micro_usd| orchestrator_core::MoneyBudget { total_micro_usd }),
                };
                // #55: a money cap the gateway could not meter is refused before anything is
                // submitted — against the registry this run would pin. `submit_charged` checks
                // the EFFECTIVE cap (G2-1): on Postgres every run is capped by its issuer.
                let registry = registry.handle().snapshot().0;
                let pricing = cmd::run::Pricing {
                    registry: &registry,
                    gateway: &gateway_pricing,
                    source: &gateway_source,
                };
                let log = boot::log_run_events(events);
                // Print the id BEFORE driving: an operator who loses the terminal
                // must still be able to find the run. `submit` calls this AFTER its
                // duplicate pre-check, so a rejected submit no longer announces an
                // effect that never happened.
                // A pause exits 0 only where another process can resume it (AG-5): never on
                // the memory backend, whose stores die with this process.
                // AG-13: on Postgres the run is charged to TORII_USER — its money limit is
                // their headroom, and its spend is recorded on their budget nodes.
                let user = boot::user_from_env();
                let out = cmd::run::submit_charged(
                    light.charging(user.as_deref()).as_ref(),
                    &scheduler,
                    run,
                    g,
                    budget,
                    env.backend.store_lifetime(),
                    &pricing,
                    || println!("submitted: {}", run.0),
                )
                .await;
                // Closes the event channel, so the log drains everything the drive reported.
                drop(scheduler);
                boot::flush_run_events(log).await;
                out
            }
        },
        Command::Worker { action } => match action {
            WorkerAction::Serve {
                interval,
                once,
                gateway_config,
                workspace_root,
            } => {
                let deps =
                    boot::heavy(&env, gateway_config.as_deref(), workspace_root.as_deref()).await?;
                let shutdown = shutdown_signal()?;
                deps.serve_worker(cmd::worker::ServeOpts { interval, once }, shutdown)
                    .await
            }
        },
        Command::Config { action } => {
            let d = boot::light(&env).await?;
            match action {
                ConfigAction::Version { json } => {
                    cmd::config::version(d.config_source.as_ref(), json).await
                }
                ConfigAction::Show => cmd::config::show(d.config_source.as_ref()).await,
                ConfigAction::Pull { dir, force } => {
                    cmd::config::pull(d.config_source.as_ref(), &dir, force).await
                }
                ConfigAction::Init { dir: Some(_), .. } => {
                    unreachable!("`config init --dir` is answered before the environment is read")
                }
                ConfigAction::Init { dir: None, yes, .. } => {
                    let mut confirm = |text: &str| {
                        cmd::config::interactive_confirm(
                            text,
                            &mut std::io::stdin().lock(),
                            &mut std::io::stderr(),
                        )
                    };
                    // The backend's own gateway config — torii's catalog on Postgres; none on
                    // memory, which takes no --gateway-config here — exactly as `push` without
                    // the flag.
                    cmd::config::init_push(
                        d.config_source.as_ref(),
                        d.scheduler_store.as_ref(),
                        d.gateway_config.as_deref(),
                        yes,
                        &mut confirm,
                    )
                    .await
                }
                ConfigAction::Push {
                    dir,
                    gateway_config,
                    yes,
                } => {
                    let mut confirm = |text: &str| {
                        cmd::config::interactive_confirm(
                            text,
                            &mut std::io::stdin().lock(),
                            &mut std::io::stderr(),
                        )
                    };
                    // ONE gateway-config source (TM-8c): torii's catalog on Postgres (a
                    // --gateway-config there is refused), the file — if given — on memory.
                    let file_source = match &d.gateway_config {
                        Some(_) => {
                            boot::gateway_config_file_for(&env.backend, gateway_config.as_deref())?
                        }
                        None => gateway_config.map(boot::FileGatewayConfigSource::new),
                    };
                    let source: Option<&dyn boot::GatewayConfigSource> = match &file_source {
                        Some(f) => Some(f),
                        None => d.gateway_config.as_deref(),
                    };
                    // The scheduler store rides the same pool `light` already opened —
                    // `push` reads it to disclose how much paused work a generation
                    // bump would move onto the new config.
                    cmd::config::push(
                        d.config_source.as_ref(),
                        d.scheduler_store.as_ref(),
                        &dir,
                        source,
                        yes,
                        &mut confirm,
                    )
                    .await
                }
            }
        }
    }
}

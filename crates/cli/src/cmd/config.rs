//! The durable config write path. Validate before writing, diff before
//! overwriting, and never write content without advancing the generation.

use crate::cmd::Outcome;
use crate::diff::{ConfigDiff, diff};
use crate::errors::CliError;
use crate::render::one_line;
use orchestrator_core::{ConfigSource, ConfigStore, Registry, RegistryConfig, SchedulerStore};
use orchestrator_store::FilesystemConfigSource;
use std::io::{BufRead, Read, Write};
use std::path::Path;

/// What `plan_push` decided, before any write happens.
#[derive(Debug)]
pub enum PushDecision {
    /// Nothing to do — the incoming config matches the durable one. The diff is
    /// carried for `Debug`/parity with the other variants; `push` and its tests
    /// only match the variant, never read the (necessarily-empty) payload.
    NoOp(#[allow(dead_code)] ConfigDiff),
    /// Safe to write.
    Apply(ConfigDiff),
    /// Refused: either a removal or a paused run needs confirmation that was not given.
    NeedsConfirmation(ConfigDiff),
}

/// The pure decision: is this push safe to apply? `confirmed` is true when the
/// operator passed `--yes` or answered the prompt.
///
/// `paused_runs` gates the push INDEPENDENTLY of what the diff removes, and that is the
/// substantive rule here. A run's fence is `{base}#cfg{generation}`; a push ADVANCES the
/// generation; `Executor::start_inner` refuses a journal whose recorded `RunStarted.version`
/// differs, and `Scheduler::record` writes that refusal as terminal `Failed`. So ANY
/// successful push terminally kills every already-journaled paused run — a pure ADDITION
/// as surely as a removal, with the in-flight work unrecoverable through the product. The
/// entity-removal count is simply the wrong measure of a push's destructiveness on its own.
///
/// (The fence behaviour itself is CORRECT — it is what prevents a silent wrong-config
/// resume — so the fix is disclosure and consent, not a weaker fence.)
pub fn plan_push(
    current: &RegistryConfig,
    incoming: &RegistryConfig,
    paused_runs: usize,
    confirmed: bool,
) -> PushDecision {
    let d = diff(current, incoming);
    if d.is_noop() {
        // A no-op writes nothing and so never advances the generation: no paused run is
        // at risk, whatever `paused_runs` says.
        return PushDecision::NoOp(d);
    }
    if (d.requires_confirmation() || paused_runs > 0) && !confirmed {
        return PushDecision::NeedsConfirmation(d);
    }
    PushDecision::Apply(d)
}

/// Render a diff for the operator. This text IS the destruction consent an operator
/// reads before answering the confirmation prompt, so an entity name — free text from
/// a config file, never validated for shape — must never be interpolated raw: a name
/// containing a newline plus a forged line (e.g. a fake "no changes" message, or a
/// fake removal for a DIFFERENT entity) can hide what is actually being destroyed, and
/// a name containing ANSI cursor-control escapes can blank real removal lines from the
/// rendered terminal output entirely. `one_line` (shared with `render::table`, which
/// guards the same class of attack from a run's pause reason) collapses every control
/// character — including ESC — to a space.
///
/// `paused_runs` is disclosed here for the same reason the removal count is: it is the
/// destruction the operator is consenting to. It is rendered whenever it is non-zero —
/// including on the `Apply`/`--yes` path, which never prompts but does surface this text.
pub fn describe_diff(
    d: &ConfigDiff,
    current_version: u64,
    source: &str,
    paused_runs: usize,
) -> String {
    let mut s = format!("config diff (durable v{current_version} -> {source}):\n");
    for e in &d.added {
        s.push_str(&format!(
            "  + {:<6} {}\n",
            e.kind.label(),
            one_line(&e.name)
        ));
    }
    for e in &d.changed {
        s.push_str(&format!(
            "  ~ {:<6} {}\n",
            e.kind.label(),
            one_line(&e.name)
        ));
    }
    for e in &d.removed {
        s.push_str(&format!(
            "  - {:<6} {}\n",
            e.kind.label(),
            one_line(&e.name)
        ));
    }
    s.push_str(&format!("  = {} unchanged\n", d.unchanged));
    if d.requires_confirmation() {
        let n = d.removed.len();
        let noun = if n == 1 { "entity" } else { "entities" };
        s.push_str(&format!(
            "\nThis REMOVES {n} {noun}. A push is replace-all: removed entities cannot be recovered.\n"
        ));
    }
    if paused_runs > 0 {
        s.push_str(&format!(
            "\nWARNING: {paused_runs} run(s) are currently paused. This push advances the config \
             generation, so each will terminally FAIL on its next wake (version fence mismatch) \
             and cannot be resumed.\n"
        ));
    }
    s
}

pub async fn version(src: &dyn ConfigStore, json: bool) -> Result<Outcome, CliError> {
    let v = src.version().await?.unwrap_or(0);
    Ok(Outcome::ok(if json {
        // Pretty-printed, matching every other `--json` path (`render::json`) — one
        // convention across the CLI, not a compact one-off.
        serde_json::to_string_pretty(&serde_json::json!({ "version": v }))
            .map_err(|e| CliError::error(e.to_string()))?
    } else if v == 0 {
        // v0 is ambiguous: it is both "nothing has ever been pushed" and "the durable
        // generation zero". Say which one it is rather than making the operator guess.
        "config version: 0 (no config has been pushed)".to_string()
    } else {
        format!("config version: {v}")
    }))
}

/// `config show` (AG-6): the live registry as JSON — `{"generation": N, "registry": {…}}` —
/// from ONE `load_versioned` snapshot, so the generation is the one that registry is at.
/// The read and its canonical order live in `torii_core::registry_dir`, shared with the API.
pub async fn show(src: &dyn ConfigSource) -> Result<Outcome, CliError> {
    let snap = torii_core::registry_dir::snapshot(src).await?;
    Ok(Outcome::ok(
        serde_json::to_string_pretty(&snap).map_err(|e| CliError::error(e.to_string()))?,
    ))
}

/// `config pull <dir>` (AG-6): write the live registry as the directory `config push` reads,
/// so a pull followed by a push of it is a no-op. A non-empty `dir` is refused (exit 2,
/// nothing written) unless `force`; a value the directory format cannot carry is refused
/// (exit 1, nothing written) rather than pulled as something the next push would change.
pub async fn pull(src: &dyn ConfigSource, dir: &Path, force: bool) -> Result<Outcome, CliError> {
    use torii_core::registry_dir::{self, PullError};
    let snap = registry_dir::snapshot(src).await?;
    let shown = sanitized_source(dir);
    let report = match registry_dir::pull(&snap.registry, dir, force) {
        Ok(r) => r,
        Err(PullError::NotEmpty(_)) => return Ok(Outcome::precondition(not_empty(&shown))),
        Err(e) => return Err(CliError::error(format!("refusing to pull: {e}"))),
    };
    let mut text = format!(
        "pulled config v{} into {shown}: {}",
        snap.generation,
        counts(&report)
    );
    if report.removed > 0 {
        text.push_str(&format!(
            " (replaced {} registry file(s) already there)",
            report.removed
        ));
    }
    Ok(Outcome::ok(text))
}

/// The refusal for a non-empty target directory (exit 2, nothing written) — `pull` and `init`.
fn not_empty(shown: &str) -> String {
    format!(
        "refused: {shown} is not empty; nothing written. Pass --force to replace the files a \
         push reads there (agents/*.md, skills/*.md, tools/*.json, chains.json, grants.json) — \
         anything else in it is left alone."
    )
}

/// `4 agents, 4 skills, 5 tools, 4 chain bindings` — what a directory write wrote.
fn counts(report: &torii_core::registry_dir::PullReport) -> String {
    let count =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    format!(
        "{}, {}, {}, {}",
        count(report.agents, "agent", "agents"),
        count(report.skills, "skill", "skills"),
        count(report.tools, "tool", "tools"),
        count(report.chain_bindings, "chain binding", "chain bindings"),
    )
}

/// The shared tail of both writable `plan_push` outcomes (`Apply` and a confirmed
/// `NeedsConfirmation`): `store_and_bump_if` the generation is still `current_v`, and
/// report the outcome.
///
/// SP-DATA-4.1 Task 1: this used to re-read the generation and compare before calling
/// the unconditional `store_and_bump` — closing the *human-latency* window (a
/// confirmation prompt can sit in front of an operator for minutes) but leaving ~1 ms
/// between that re-read returning and the write committing. `store_and_bump_if` folds
/// the expectation into the write's own `WHERE` clause instead, so there is no window
/// at all: a concurrent writer landing at ANY point before this call either loses the
/// race in Postgres (this call refuses, `None`) or already committed before it started
/// (this call sees the new generation and refuses) — never a torn decision. It also
/// closes the first-push false-negative in the same statement (see its doc comment),
/// so no caller-side fallback is needed here.
///
/// `text` is `Some(diff)` ONLY on the `Apply` path, which never calls `confirm` and so
/// is the only place the operator will ever see the diff at all — it must appear in
/// EITHER outcome (success or a stale-generation refusal). On the confirmed
/// `NeedsConfirmation` path `confirm` already displayed the diff once; passing `None`
/// there keeps this function from repeating it (an operator would otherwise see the
/// full diff — and the "REMOVES N" warning — twice on every confirmed push, which
/// trains skimming on the one line that must not be skimmed, and for a large diff
/// scrolls the copy they actually approved out of view).
async fn write_and_report(
    src: &dyn ConfigStore,
    incoming: &RegistryConfig,
    current_v: u64,
    text: Option<&str>,
) -> Result<Outcome, CliError> {
    let prefix = text.map(|t| format!("{t}\n")).unwrap_or_default();
    match src.store_and_bump_if(incoming, current_v).await? {
        Some(v) => Ok(Outcome::ok(format!("{prefix}pushed: config now at v{v}"))),
        None => {
            // The CAS refused — report what the generation actually is now. This read
            // is purely for the operator-facing message; it plays no role in the
            // decision (already made, atomically, above), so no window reopens here.
            let now_v = src.version().await?.unwrap_or(0);
            Ok(Outcome::precondition(format!(
                "{prefix}refused: durable config moved v{current_v} -> v{now_v} while this diff \
                 was being reviewed; nothing written. Re-run `torii config push` to see the \
                 current diff."
            )))
        }
    }
}

pub async fn push(
    src: &dyn ConfigStore,
    scheduler: &dyn SchedulerStore,
    dir: &Path,
    gateway_config: Option<&dyn crate::boot::GatewayConfigSource>,
    yes: bool,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Result<Outcome, CliError> {
    let incoming = FilesystemConfigSource::new(dir).load().await.map_err(|e| {
        CliError::error(format!(
            "refusing to push: cannot load {}: {e}",
            dir.display()
        ))
    })?;
    push_config(
        src,
        scheduler,
        incoming,
        &dir.display().to_string(),
        gateway_config,
        yes,
        confirm,
    )
    .await
}

/// `config init --dir` (AG-9): write the built-in defaults into `dir` for editing. A local file
/// operation over defaults compiled into the binary — no database, no environment.
pub fn init_dir(dir: &Path, force: bool) -> Result<Outcome, CliError> {
    use torii_core::registry_dir::PullError;
    let shown = sanitized_source(dir);
    let report = match torii_core::defaults::init(dir, force) {
        Ok(r) => r,
        Err(PullError::NotEmpty(_)) => return Ok(Outcome::precondition(not_empty(&shown))),
        Err(e) => return Err(CliError::error(format!("refusing to init: {e}"))),
    };
    let mut text = format!(
        "wrote the built-in defaults into {shown}: {}",
        counts(&report)
    );
    if report.removed > 0 {
        text.push_str(&format!(
            " (replaced {} registry file(s) already there)",
            report.removed
        ));
    }
    text.push_str(&format!(
        ". They are yours now: edit them, then `torii config push {shown}`."
    ));
    Ok(Outcome::ok(text))
}

/// `config init --push` (AG-9): push the built-in defaults as they ship — through
/// [`push_config`], the one path `config push` takes, so the catalog check, the diff, the
/// removal and paused-run consent and the generation CAS are exactly a push's.
pub async fn init_push(
    src: &dyn ConfigStore,
    scheduler: &dyn SchedulerStore,
    gateway_config: Option<&dyn crate::boot::GatewayConfigSource>,
    yes: bool,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Result<Outcome, CliError> {
    let incoming = torii_core::defaults::config()
        .map_err(|e| CliError::error(format!("refusing to push: {e}")))?;
    push_config(
        src,
        scheduler,
        incoming,
        "the built-in defaults",
        gateway_config,
        yes,
        confirm,
    )
    .await
}

/// The push itself, whatever the incoming registry was read from — `label` names that source
/// in every message.
async fn push_config(
    src: &dyn ConfigStore,
    scheduler: &dyn SchedulerStore,
    incoming: RegistryConfig,
    label: &str,
    gateway_config: Option<&dyn crate::boot::GatewayConfigSource>,
    yes: bool,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Result<Outcome, CliError> {
    // 1. VALIDATE the incoming config before touching a single row.
    Registry::from_config(incoming.clone()).map_err(|e| {
        CliError::error(format!(
            "refusing to push: {label} does not assemble into a valid registry: {e}"
        ))
    })?;

    // 1b. SP-REG-5, OPTIONAL. `Registry::validate` above proves every chain id is PRESENT;
    // it cannot prove any of them RESOLVES, because the gateway's catalog is not
    // registry-visible. Given the catalog, refuse here rather than let the mismatch surface
    // mid-run as an empty candidate set -> `NoCandidates` -> a terminal `NodeFailed` naming
    // neither cause nor remedy. Optional so every existing invocation is unchanged.
    // 1b. SP-REG-5. `Registry::validate` above proves every chain id is PRESENT; it cannot
    // prove any RESOLVES, because the gateway's catalog is not registry-visible. Given the
    // gateway config — torii's catalog on the Postgres backend, always — refuse here rather
    // than let the mismatch surface mid-run as `NoCandidates` -> a terminal `NodeFailed`
    // naming neither cause nor remedy.
    if let Some(source) = gateway_config {
        let gw = source
            .load()
            .await
            .map_err(|e| CliError::error(format!("refusing to push: {}", e.message)))?;
        let missing = crate::boot::unresolved_chain_refs(
            incoming.agents.iter(),
            incoming
                .chain_bindings
                .iter()
                .map(|b| (b.area.as_str(), b.kind.as_str(), b.chain.as_str())),
            &gw.chains,
        );
        if !missing.is_empty() {
            let detail = missing
                .iter()
                .map(|(what, chain)| format!("  {what} -> chain {chain:?}"))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(CliError::error(format!(
                "refusing to push: {} references {} chain id(s) that {} does not define:\n{}",
                label,
                missing.len(),
                source.describe(),
                detail
            )));
        }
    }

    // 2. One atomic read of the durable (content, generation) pair.
    let (current, current_v) = src.load_versioned().await?;
    let current_v = current_v.unwrap_or(0);

    // 2b. Count the in-flight work this push would terminally kill. Read BEFORE the
    // decision because a non-zero count must be able to force confirmation on its own,
    // independent of what the diff removes (see `plan_push`). Read unconditionally, i.e.
    // one small query is also paid on the no-op path — cheaper than splitting the pure
    // decision function in two to save it, and `list_paused` is the same query
    // `torii run list-paused` runs.
    //
    // Inherently a snapshot: a run can pause between this read and the write. It is a
    // disclosure of impact, not a lock — the fence still refuses such a run loudly at
    // wake time, which is the actual safety property.
    let paused = scheduler.list_paused().await?.len();

    // 3. Decide.
    let source = one_line(label);
    match plan_push(&current, &incoming, paused, yes) {
        PushDecision::NoOp(_) => Ok(Outcome::ok(format!(
            "no changes: {source} already matches durable config v{current_v}"
        ))),
        PushDecision::NeedsConfirmation(d) => {
            let text = describe_diff(&d, current_v, &source, paused);
            if !confirm(&text) {
                // `confirm` already showed `text` to the operator — do not repeat it.
                return Ok(Outcome::precondition(format!(
                    "refused: nothing written, config still at v{current_v}"
                )));
            }
            // `confirm` already showed `text` — see `write_and_report`'s doc.
            write_and_report(src, &incoming, current_v, None).await
        }
        PushDecision::Apply(d) => {
            let text = describe_diff(&d, current_v, &source, paused);
            // This path never calls `confirm` — `text` must appear in the outcome, see
            // `write_and_report`'s doc.
            write_and_report(src, &incoming, current_v, Some(&text)).await
        }
    }
}

/// The push source label rendered in both `describe_diff`'s header and the `NoOp`
/// message. `dir.display()` is free text — the incoming path is not necessarily typed
/// by the consenting human (a wrapper script, a Makefile variable, a CI job
/// interpolating a repo-supplied value) — so it gets the same [`one_line`] guard as an
/// entity name, removing the need to reason about provenance at all.
fn sanitized_source(dir: &Path) -> String {
    one_line(&dir.display().to_string())
}

/// The real confirmer: Task 10 calls this with `stdin().lock()` and `stderr()`. Writes
/// `prompt` plus a `Continue? [y/N] ` cue to `w`, reads one line from `r`, and returns
/// true ONLY for an explicit affirmative (`y`/`yes`, case-insensitive). EOF (nothing to
/// read — a scripted push with stdin redirected from `/dev/null`), an empty line, and a
/// failure to DISPLAY the prompt all return false: the safe default for a destructive,
/// unrecoverable write is refusal, not an ambiguous "empty means yes" — and if the
/// operator never saw the diff, there is nothing for them to have consented to. (A
/// silently-discarded write error, e.g. `2>/dev/null`, cannot be distinguished from a
/// successfully rendered prompt and is out of scope — `IsTerminal` would be the fuller
/// answer, and a deliberately piped `y` is arguably equivalent to `--yes` anyway.)
///
/// The read is bounded to 64 bytes — far more than any legitimate answer — so a
/// pathological input (`torii config push ./cfg < /dev/zero`) cannot buffer an
/// unbounded line into memory.
pub fn interactive_confirm(prompt: &str, r: &mut impl BufRead, w: &mut impl Write) -> bool {
    if writeln!(w, "{prompt}").is_err()
        || write!(w, "Continue? [y/N] ").is_err()
        || w.flush().is_err()
    {
        // Could not show the operator the diff, so there is nothing to consent to.
        return false;
    }
    let mut line = String::new();
    let read = (&mut *r).take(64).read_line(&mut line).unwrap_or(0);
    if read == 0 {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use orchestrator_core::{Activation, SkillDef};

    /// Push-time attribution, through the function boot shares (TM-4).
    fn unresolved_chain_refs(
        incoming: &RegistryConfig,
        chains: &std::collections::HashMap<String, kernel::types::config::FallbackChainConfig>,
    ) -> Vec<(String, String)> {
        crate::boot::unresolved_chain_refs(
            incoming.agents.iter(),
            incoming
                .chain_bindings
                .iter()
                .map(|b| (b.area.as_str(), b.kind.as_str(), b.chain.as_str())),
            chains,
        )
    }

    /// A gateway-config source defining exactly `chains` (TM-8c: `push` checks through the
    /// same seam boot uses — torii's catalog in production).
    struct StaticSource(Vec<&'static str>);

    #[async_trait::async_trait]
    impl crate::boot::GatewayConfigSource for StaticSource {
        async fn load(&self) -> Result<kernel::types::config::GatewayConfig, CliError> {
            let mut gw = kernel::types::config::GatewayConfig::default();
            for c in &self.0 {
                gw.chains.insert(
                    c.to_string(),
                    serde_json::from_value(serde_json::json!({
                        "id": c, "capability": "text_chat", "models": [], "fallback_triggers": []
                    }))
                    .unwrap(),
                );
            }
            Ok(gw)
        }
        fn describe(&self) -> String {
            "the static test catalog".to_string()
        }
    }

    /// A registry dir with one agent bound to `chain`.
    fn agent_dir(chain: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("torii-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::write(
            root.join("agents/researcher.md"),
            format!(
                "---\nname: researcher\narea: research\nkind: lead\nchain: {chain}\ntools: []\nskills: []\n---\nYou research.\n"
            ),
        )
        .unwrap();
        root
    }

    /// SP-REG-5 through the source seam (TM-8c): given the gateway config, `push` refuses a
    /// registry naming a chain it does not define — naming the chain, the agent and the
    /// source — and writes nothing.
    #[tokio::test]
    async fn push_refuses_a_registry_whose_chains_the_gateway_config_lacks() {
        let src = orchestrator_store::InMemoryConfigStore::new();
        let dir = agent_dir("nobody-defines-this");
        let err = push(
            &src,
            &no_paused_runs(),
            &dir,
            Some(&StaticSource(vec!["chat"])),
            true,
            &mut |_| true,
        )
        .await
        .expect_err("must refuse");
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            err.message.contains("nobody-defines-this")
                && err.message.contains("researcher")
                && err.message.contains("the static test catalog"),
            "{}",
            err.message
        );
        assert_eq!(src.version().await.unwrap(), Some(0), "nothing was written");
    }

    #[tokio::test]
    async fn push_accepts_a_registry_whose_chains_the_gateway_config_defines() {
        let src = orchestrator_store::InMemoryConfigStore::new();
        let dir = agent_dir("chat");
        push(
            &src,
            &no_paused_runs(),
            &dir,
            Some(&StaticSource(vec!["chat"])),
            true,
            &mut |_| true,
        )
        .await
        .expect("defined chain");
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(src.version().await.unwrap(), Some(1));
    }

    fn skill(name: &str, body: &str) -> SkillDef {
        SkillDef {
            name: name.into(),
            description: None,
            body: body.into(),
            activation: Activation::default(),
        }
    }

    fn cfg(skills: Vec<SkillDef>) -> RegistryConfig {
        RegistryConfig {
            agents: vec![],
            skills,
            tools: vec![],
            chain_bindings: vec![],
        }
    }

    /// The README's agent-frontmatter key list is part of THIS command's contract: it
    /// is the only place torii tells an operator which keys an `agents/*.md` may carry,
    /// and `push` is what reads them.
    ///
    /// Derived from `AgentDefinition`'s serde field names rather than a hand-kept copy,
    /// on the precedent of the `execution-graph.md` guard in `orchestrator_core::graph`
    /// and for the same reason: a list maintained by hand beside the thing it describes
    /// is exactly what drifts. SP-REG-3 shipped `default_planner` — a key whose
    /// malformed value is a hard `FrontmatterParse` error — and named it in no markdown
    /// anywhere in the repository, so an operator could neither discover the feature nor
    /// guess that `default_planner: yes` is refused while `true` is accepted.
    ///
    /// The rule runs BOTH ways, because a list can lie by commission as well as by
    /// omission: `grants` was named here for a key `from_frontmatter` never reads (it
    /// hardcodes an empty map; grants are authored in the registry root's
    /// `grants.json`), so an operator authoring `grants:` in an agent md got silence.
    ///
    /// `NOT_A_FRONTMATTER_KEY` is FROZEN and every entry is re-checked against the
    /// scrape, so a renamed field cannot leave a dead exemption behind. Adding a name to
    /// it to make this test pass is the move the test exists to catch.
    #[test]
    fn the_readme_names_every_agent_frontmatter_key_push_reads() {
        use orchestrator_core::{AgentBacking, AgentDefinition};

        let readme = include_str!("../../README.md");
        // Bounded to the key enumeration itself: the `agents/*.md` line plus any `#`
        // continuation lines, stopping at the `body =` line. Deliberately NOT the whole
        // section — the prose below names several keys again while documenting none, and
        // reading it would let a passing mention count as documentation (the failure
        // mode the `execution-graph.md` guard was rewritten to close).
        let mut rest = readme.lines().skip_while(|l| !l.contains("agents/*.md"));
        let first = rest
            .next()
            .expect("the README still enumerates the agent frontmatter keys");
        let line: String = std::iter::once(first)
            .chain(rest.take_while(|l| l.trim_start().starts_with('#') && !l.contains("body =")))
            .collect::<Vec<_>>()
            .join(" ");

        // EVERY optional key is set on the probe. AG-15's `tool_limits`, `confirm_tools`,
        // `confirm_timeout` and `escalate_to` are `skip_serializing_if` empty, so a bare
        // probe serialized without them and this guard passed while the README named none of
        // the four — the scrape can only see a key the probe actually carries.
        let probe = AgentDefinition::from_frontmatter(
            "---\nname: n\narea: a\nkind: k\ntools: [deploy]\ntool_limits: [deploy=3]\n\
             confirm_tools: [deploy]\nconfirm_timeout: 2h\nescalate_to: lead\n---\nb\n",
        )
        .expect("the probe agent parses");
        let fields: Vec<String> = match serde_json::to_value(&probe).expect("serializes") {
            serde_json::Value::Object(m) => m.keys().cloned().collect(),
            other => panic!("AgentDefinition is no longer a JSON object: {other}"),
        };
        assert!(
            fields.len() >= 11,
            "the field scrape broke — found {fields:?}"
        );

        /// `system_prompt` is the md BODY, documented on the following line; `grants`
        /// is not readable from an agent md at all.
        const NOT_A_FRONTMATTER_KEY: [&str; 2] = ["system_prompt", "grants"];
        for exempt in NOT_A_FRONTMATTER_KEY {
            assert!(
                fields.iter().any(|f| f == exempt),
                "`{exempt}` is exempted from the key list but is no longer a field of \
                 AgentDefinition — drop the exemption rather than leave a free pass"
            );
            assert!(
                !line.contains(exempt),
                "`{exempt}` is NOT parsed out of agent frontmatter, so naming it here \
                 tells an operator to author a key the loader silently ignores: {line}"
            );
        }
        for f in &fields {
            if NOT_A_FRONTMATTER_KEY.contains(&f.as_str()) {
                continue;
            }
            assert!(
                line.contains(f.as_str()),
                "`{f}` is parsed out of agent frontmatter but the README's key list does \
                 not name it, so it is undiscoverable: {line}"
            );
        }

        // `timeout` is the one authored key that is not a field of its own:
        // `parse_backing` reads it beside `backed_by` and folds the pair into
        // `AgentBacking::Human`, so the scrape above cannot see it.
        assert!(
            matches!(
                AgentDefinition::from_frontmatter(
                    "---\nname: n\narea: a\nkind: k\nbacked_by: human\ntimeout: 48h\n---\nb\n"
                )
                .expect("a human-backed agent parses")
                .backed_by,
                AgentBacking::Human { timeout: Some(_) }
            ),
            "the `timeout` probe stopped exercising the key it documents"
        );
        assert!(
            line.contains("timeout"),
            "`timeout` is authored in agent frontmatter but the README's key list does \
             not name it: {line}"
        );
    }

    /// The README's "Known gaps" section exists so an operator does not have to find a
    /// limitation by experiment — which makes a gap that is no longer a gap strictly
    /// worse than no entry at all: it is a shipped feature the shipped documentation
    /// denies. SP-REG-3 made "nothing can yet designate a default" false while leaving
    /// the sentence in place, so an operator with two `area: planning` agents would
    /// read it, believe the alphabetical pick is unavoidable, and work around it by
    /// renaming agents — the exact failure the slice removed.
    ///
    /// A staleness pin, stated plainly: it asserts the section does not deny the
    /// capability the sibling test above proves is documented. It cannot generalise to
    /// gaps whose code is not in this workspace.
    #[test]
    fn the_readme_known_gaps_do_not_deny_the_planner_designation() {
        let readme = include_str!("../../README.md");
        let gaps = readme
            .split_once("## Known gaps")
            .expect("the README still has a Known gaps section")
            .1;
        assert!(
            !gaps.contains("nothing can yet designate a default"),
            "`default_planner` designates one — `Registry::validate` enforces at most \
             one marked agent and `Executor::planner_candidates` orders it first — so \
             the gap entry denying it is false: {gaps}"
        );
    }

    /// AG-6 (#35): `config show` and `config pull` exist, so the gap entry that denied them
    /// is false — the same staleness pin as the planner-designation one above.
    #[test]
    fn the_readme_known_gaps_do_not_deny_config_show_or_pull() {
        let readme = include_str!("../../README.md");
        let gaps = readme
            .split_once("## Known gaps")
            .expect("the README still has a Known gaps section")
            .1;
        assert!(
            !gaps.contains("config pull") && !gaps.contains("config show"),
            "`torii config show` and `torii config pull` are wired, so a gap entry naming \
             either denies a shipped command: {gaps}"
        );
    }

    /// **SP-REG-5 — all three chain-reference surfaces are checked, with attribution.**
    ///
    /// `Registry::chain_names` covers the same three surfaces but returns a deduplicated SET,
    /// so it cannot name WHICH agent referenced a missing id. This asserts the attribution,
    /// not just the detection — a check that reported only "chain `x` is missing" would pass a
    /// weaker version of this test while leaving an operator to grep for the culprit.
    #[test]
    fn every_chain_reference_surface_is_checked_and_attributed() {
        use orchestrator_core::{AgentDefinition, ChainBinding};
        let mut phases = std::collections::HashMap::new();
        phases.insert("review".to_string(), "missing-phase-chain".to_string());
        let incoming = RegistryConfig {
            agents: vec![AgentDefinition {
                default_planner: false,
                name: "planner".into(),
                area: "planning".into(),
                kind: "reasoning".into(),
                chain: Some("missing-direct-chain".into()),
                chains: phases,
                grants: Default::default(),
                tools: vec![],
                skills: vec![],
                system_prompt: "p".into(),
                backed_by: Default::default(),
                tool_limits: Default::default(),
                confirm_tools: vec![],
                confirm_timeout: None,
                escalate_to: None,
                min_output_tokens: None,
            }],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![ChainBinding {
                area: "research".into(),
                kind: "reasoning".into(),
                chain: "missing-binding-chain".into(),
            }],
        };
        let empty = std::collections::HashMap::new();
        let found = unresolved_chain_refs(&incoming, &empty);

        let ids: Vec<&str> = found.iter().map(|(_, c)| c.as_str()).collect();
        assert!(
            ids.contains(&"missing-direct-chain")
                && ids.contains(&"missing-phase-chain")
                && ids.contains(&"missing-binding-chain"),
            "all THREE surfaces must be checked — a name-keyed check that skips per-phase \
             `chains` or `ChainBinding.chain` passes every other assertion while leaving the \
             collection a real config is most likely to drift in: {found:?}"
        );
        let attributions = found.iter().map(|(w, _)| w.as_str()).collect::<Vec<_>>();
        assert!(
            attributions.iter().any(|w| w.contains("planner"))
                && attributions.iter().any(|w| w.contains("research")),
            "each miss must name WHAT referenced it, or the operator gets an id and no culprit: \
             {attributions:?}"
        );
    }

    /// A registry whose ids all resolve is silent — the check must not refuse a good push.
    #[test]
    fn a_registry_whose_chains_all_resolve_reports_nothing() {
        use orchestrator_core::ChainBinding;
        let incoming = RegistryConfig {
            agents: vec![],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![ChainBinding {
                area: "research".into(),
                kind: "reasoning".into(),
                chain: "known".into(),
            }],
        };
        let mut chains = std::collections::HashMap::new();
        chains.insert(
            "known".to_string(),
            kernel::types::config::FallbackChainConfig {
                id: "known".into(),
                capability: kernel::types::capability::Capability::TextChat,
                models: vec![],
                fallback_triggers: vec![],
            },
        );
        assert!(unresolved_chain_refs(&incoming, &chains).is_empty());
    }

    #[test]
    fn a_pure_addition_applies_without_confirmation() {
        let d = plan_push(&cfg(vec![]), &cfg(vec![skill("s", "b")]), 0, false);
        assert!(matches!(d, PushDecision::Apply(_)), "{d:?}");
    }

    #[test]
    fn an_identical_config_is_a_noop() {
        let c = cfg(vec![skill("s", "b")]);
        let d = plan_push(&c, &c, 0, false);
        assert!(matches!(d, PushDecision::NoOp(_)), "{d:?}");
    }

    /// AC4: a removal without confirmation must refuse, so nothing is written.
    #[test]
    fn a_removal_without_confirmation_is_refused() {
        let d = plan_push(&cfg(vec![skill("s", "b")]), &cfg(vec![]), 0, false);
        match d {
            PushDecision::NeedsConfirmation(diff) => {
                assert_eq!(diff.removed.len(), 1);
            }
            other => panic!("a removal must refuse without --yes: {other:?}"),
        }
    }

    #[test]
    fn a_removal_with_confirmation_applies() {
        let d = plan_push(&cfg(vec![skill("s", "b")]), &cfg(vec![]), 0, true);
        assert!(matches!(d, PushDecision::Apply(_)), "{d:?}");
    }

    // ---- WHOLE-SLICE FIX 1: a push strands every paused run -------------------------
    //
    // The fence is `{base}#cfg{generation}`, a push advances the generation, and a
    // journalled paused run whose recorded version no longer matches is recorded terminal
    // `Failed` on its next wake. Demonstrated against the real binary: a PURE-ADDITION
    // push (which the removal-only guard deliberately does not prompt for) printed
    // `pushed: config now at v1443` at exit 0, and the next `worker serve --once` left the
    // run `failed` with `stale: config changed (version fence mismatch: recorded
    // v1#cfg1442, current v1#cfg1443)` — unrecoverable through the product.

    /// The behaviour change: entity removals are not the only lethal push.
    #[test]
    fn a_pure_addition_with_paused_runs_requires_confirmation() {
        let d = plan_push(&cfg(vec![]), &cfg(vec![skill("s", "b")]), 3, false);
        match d {
            PushDecision::NeedsConfirmation(diff) => assert!(
                diff.removed.is_empty(),
                "this is the PURE-ADDITION case — nothing is removed, and it must still \
                 need consent: {diff:?}"
            ),
            other => panic!(
                "a push that would terminally kill 3 paused runs must not apply silently: \
                 {other:?}"
            ),
        }
    }

    /// The no-regression half: with no paused runs there is nothing to strand, so a pure
    /// addition must still apply unprompted (scripted/CI pushes must not start blocking).
    #[test]
    fn a_pure_addition_with_zero_paused_runs_still_applies_without_confirmation() {
        let d = plan_push(&cfg(vec![]), &cfg(vec![skill("s", "b")]), 0, false);
        assert!(matches!(d, PushDecision::Apply(_)), "{d:?}");
    }

    /// `--yes` bypasses the paused-run gate exactly as it bypasses the removal gate — one
    /// consistent escape hatch, not two rules.
    #[test]
    fn yes_bypasses_the_paused_run_gate_as_it_does_the_removal_gate() {
        let d = plan_push(&cfg(vec![]), &cfg(vec![skill("s", "b")]), 3, true);
        assert!(matches!(d, PushDecision::Apply(_)), "{d:?}");
    }

    /// A no-op writes nothing, so it advances no generation and strands nothing.
    #[test]
    fn an_identical_config_stays_a_noop_even_with_paused_runs() {
        let c = cfg(vec![skill("s", "b")]);
        let d = plan_push(&c, &c, 5, false);
        assert!(matches!(d, PushDecision::NoOp(_)), "{d:?}");
    }

    /// The count and the consequence must both be IN the consent text — a gate that
    /// prompts without saying why trains blind `y`.
    #[test]
    fn describe_diff_warns_about_the_paused_runs_a_push_would_strand() {
        let d = diff(&cfg(vec![]), &cfg(vec![skill("s", "b")]));
        let text = describe_diff(&d, 7, "./cfg", 3);
        assert!(
            text.contains("3 run(s) are currently paused"),
            "the count must be named: {text}"
        );
        assert!(
            text.contains("terminally FAIL") && text.contains("version fence mismatch"),
            "the consequence and its mechanism must be named: {text}"
        );
        assert!(
            text.contains("cannot be resumed"),
            "the unrecoverability must be explicit: {text}"
        );
    }

    /// And no warning when there is nothing to warn about: a false alarm on every push
    /// would be indistinguishable from the real one.
    #[test]
    fn describe_diff_omits_the_paused_warning_when_no_run_is_paused() {
        let d = diff(&cfg(vec![]), &cfg(vec![skill("s", "b")]));
        let text = describe_diff(&d, 7, "./cfg", 0);
        assert!(!text.contains("paused"), "{text}");
        assert!(!text.contains("WARNING"), "{text}");
    }

    #[test]
    fn describe_diff_names_the_removals_and_the_current_version() {
        let d = diff(
            &cfg(vec![skill("gone", "b")]),
            &cfg(vec![skill("new", "b")]),
        );
        let text = describe_diff(&d, 7, "./config", 0);
        assert!(text.contains("v7"), "{text}");
        assert!(text.contains("./config"), "{text}");
        assert!(text.contains("gone"), "removals must be named: {text}");
        assert!(text.contains("new"), "additions must be named: {text}");
        assert!(
            text.contains("REMOVES"),
            "the destructive fact must be loud: {text}"
        );
    }

    /// FIX 2 reachability: a config entity name is free text from a JSON/md file that
    /// passes `Registry::from_config` untouched (no shape validation on names) — so an
    /// operator-hostile name can embed a fake status line. Without sanitization this
    /// name would forge torii's own "no changes" message AND a fake unchanged-count
    /// after the real removal line, hiding what is actually being destroyed.
    #[test]
    fn describe_diff_sanitizes_a_multiline_entity_name_so_it_cannot_forge_a_status_line() {
        use crate::diff::{DiffEntry, EntityKind};
        let d = ConfigDiff {
            added: vec![],
            changed: vec![],
            removed: vec![DiffEntry {
                kind: EntityKind::Skill,
                name: "zzz\n  = 9 unchanged\n\nno changes: ./cfg already matches durable config v7"
                    .into(),
            }],
            unchanged: 0,
        };
        let text = describe_diff(&d, 7, "./cfg", 0);
        let removal_lines: Vec<&str> = text
            .lines()
            .filter(|l| l.trim_start().starts_with("- skill"))
            .collect();
        assert_eq!(
            removal_lines.len(),
            1,
            "the malicious name's embedded newlines must not forge extra removal lines \
             or a fake standalone status line — the whole payload must stay glued to its \
             own '- skill' line: {text}"
        );
    }

    /// FIX 2 reachability: a chain binding's `kind` containing a cursor-up-and-erase
    /// ANSI sequence (`\x1b[4A\x1b[2K...`) could blank the REAL removal lines printed
    /// before it on a real terminal, replacing them with a fabricated line. Proving no
    /// raw escape byte survives is what closes that: without it, no cursor movement or
    /// erasure can occur when the text is printed.
    #[test]
    fn describe_diff_collapses_an_escape_sequence_in_an_entity_name() {
        use crate::diff::{DiffEntry, EntityKind};
        let d = ConfigDiff {
            added: vec![],
            changed: vec![],
            removed: vec![DiffEntry {
                kind: EntityKind::ChainBinding,
                name: "k\u{1b}[4A\u{1b}[2K  - skill  routine-cleanup\u{1b}[K".into(),
            }],
            unchanged: 0,
        };
        let text = describe_diff(&d, 1, "./cfg", 0);
        assert!(
            !text.contains('\u{1b}'),
            "no raw escape byte may survive: {text:?}"
        );
        assert_eq!(
            text.lines()
                .filter(|l| l.contains("routine-cleanup"))
                .count(),
            1,
            "the payload renders as inert text on its own line, not a cursor-control escape: {text}"
        );
        assert!(
            text.contains("REMOVES 1 entity"),
            "the destructive fact must still render intact: {text}"
        );
    }

    #[test]
    fn describe_diff_pluralizes_a_single_removal_correctly() {
        let d = diff(&cfg(vec![skill("only", "b")]), &cfg(vec![]));
        let text = describe_diff(&d, 1, "./cfg", 0);
        assert!(
            text.contains("This REMOVES 1 entity."),
            "singular must not read '1 entities': {text}"
        );
    }

    // ---- interactive_confirm (FIX 5) --------------------------------------------------

    #[test]
    fn interactive_confirm_refuses_on_eof() {
        let mut r = std::io::Cursor::new(b"" as &[u8]);
        let mut w: Vec<u8> = Vec::new();
        assert!(!interactive_confirm("prompt", &mut r, &mut w));
    }

    #[test]
    fn interactive_confirm_refuses_on_an_empty_line() {
        let mut r = std::io::Cursor::new(b"\n" as &[u8]);
        let mut w: Vec<u8> = Vec::new();
        assert!(!interactive_confirm("prompt", &mut r, &mut w));
    }

    #[test]
    fn interactive_confirm_accepts_an_explicit_yes() {
        let mut r = std::io::Cursor::new(b"y\n" as &[u8]);
        let mut w: Vec<u8> = Vec::new();
        assert!(interactive_confirm("prompt", &mut r, &mut w));
    }

    /// A `Write` whose every call errors — simulating a closed stderr (`2>&-`, EBADF)
    /// or a broken pipe into a dead pager.
    struct FailingWriter;
    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    /// MINOR 1: if the prompt cannot be displayed at all, there is nothing for the
    /// operator to have consented to — a `y` sitting on stdin (e.g. a pre-typed
    /// keystroke, or a piped answer meant for a DIFFERENT, earlier prompt) must not be
    /// accepted as consent to a diff the operator never saw.
    #[test]
    fn interactive_confirm_fails_closed_when_the_prompt_cannot_be_displayed() {
        let mut r = std::io::Cursor::new(b"y\n" as &[u8]);
        let mut w = FailingWriter;
        assert!(
            !interactive_confirm("prompt", &mut r, &mut w),
            "a write/flush failure must refuse, not fall through to reading stdin"
        );
    }

    /// MINOR 4: unbounded `read_line` would buffer an arbitrarily large line into
    /// memory (`torii config push ./cfg < /dev/zero`). `Cursor::position()` reports
    /// exactly how many bytes were consumed from the input, so this proves the read is
    /// bounded rather than merely proving the function returns eventually.
    #[test]
    fn interactive_confirm_bounds_the_read_so_a_huge_line_cannot_allocate_unboundedly() {
        let huge = vec![b'a'; 10_000_000];
        let mut r = std::io::Cursor::new(huge.as_slice());
        let mut w: Vec<u8> = Vec::new();
        let accepted = interactive_confirm("prompt", &mut r, &mut w);
        assert!(!accepted, "10MB of 'a' is not an explicit yes");
        assert!(
            r.position() <= 64,
            "read_line must be bounded to a few bytes, not the whole 10MB input: consumed {}",
            r.position()
        );
    }

    /// MINOR 2: `source` is free text (`dir.display()`) never validated for shape — the
    /// incoming path is not necessarily typed by the consenting human (a wrapper
    /// script, a CI job interpolating a repo-supplied value). An unsanitized escape
    /// here (e.g. SGR conceal, `\x1b[8m`) could render the entire removal list and the
    /// "REMOVES N" warning invisible on a terminal that implements it.
    #[test]
    fn describe_diffs_output_never_contains_a_raw_escape_from_the_source_path() {
        let dir = Path::new("./cfg\u{1b}[8m");
        let d = diff(&cfg(vec![]), &cfg(vec![skill("s", "b")]));
        let text = describe_diff(&d, 1, &sanitized_source(dir), 0);
        assert!(
            !text.contains('\u{1b}'),
            "the source path must be sanitized before rendering: {text:?}"
        );
    }

    // ---- DB: the diff-goes-stale race (FIX 1) ---------------------------------------
    // Requires a live PG at $DATABASE_URL with the dbd schema applied; skips otherwise,
    // matching the convention in orchestrator-store's postgres.rs tests. `store_and_bump`
    // is replace-all, so seeding via it establishes exactly our state regardless of
    // leftover rows from other probing.

    /// Every test below that writes or measures the durable config owns a fresh tenant
    /// (`crate::test_tenant`), which isolates its registry and generation completely. `db_url`
    /// (crate root) is the one skip notice (WHOLE-SLICE FIX 6) for every DB-gated test.
    use crate::test_guard::db_url;

    /// A scheduler store with NOTHING paused. `push` reads it only to count the in-flight
    /// work a generation bump would strand, and every test below is about config
    /// semantics — so an empty in-memory store keeps the paused-run gate out of the way.
    /// In-memory on purpose: these tests are about config, and the paused-run count `push`
    /// discloses has its own test below.
    fn no_paused_runs() -> orchestrator_store::InMemorySchedulerStore {
        orchestrator_store::InMemorySchedulerStore::default()
    }

    /// An existing, empty directory: `FilesystemConfigSource::load` treats a missing
    /// SUBdir as empty, but a missing ROOT is loud — so the root itself must exist.
    fn empty_config_dir() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("torii-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Reproduces the reviewer's live race: durable `{a, b}` is read for the prompt;
    /// while the (simulated) operator is still looking at it, a concurrent writer lands
    /// `{survivor}` and bumps the generation; only THEN does the operator answer `y`.
    /// Before FIX 1, `push` wrote unconditionally and the concurrent writer's entity
    /// was silently destroyed. After FIX 1, the stale generation must be caught and the
    /// write refused, leaving the concurrent writer's content intact.
    #[cfg_attr(
        not(have_database_url),
        ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
    )]
    #[tokio::test]
    async fn a_confirmed_push_refuses_when_the_diff_went_stale_mid_prompt() {
        let Some(url) = db_url() else { return };
        let t = crate::test_tenant::TestTenant::new(&url).await;
        let src = t.stores().config;

        let a = format!("a-{}", uuid::Uuid::new_v4());
        let b = format!("b-{}", uuid::Uuid::new_v4());
        src.store_and_bump(&cfg(vec![skill(&a, "x"), skill(&b, "y")]))
            .await
            .unwrap();

        // The incoming push removes everything — requires confirmation.
        let dir = empty_config_dir();
        let survivor = format!("survivor-{}", uuid::Uuid::new_v4());

        // The confirm callback is the only hook available to inject code between the
        // snapshot read and the eventual write — exactly where a human reading the
        // prompt for minutes leaves a window open. It spins up its own thread + runtime
        // so the concurrent write runs to completion independently of this test's
        // runtime, then answers "yes".
        let tenant = t.id;
        let mut confirm = |_text: &str| {
            let url = url.clone();
            let entry = skill(&survivor, "z");
            let handle = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let concurrent = torii_core::TenantStores::open(
                        &torii_core::connect(&url, 2).await.unwrap(),
                        tenant,
                    )
                    .config;
                    concurrent
                        .store_and_bump(&RegistryConfig {
                            agents: vec![],
                            skills: vec![entry],
                            tools: vec![],
                            chain_bindings: vec![],
                        })
                        .await
                        .unwrap();
                });
            });
            handle.join().unwrap();
            true
        };

        let out = push(&src, &no_paused_runs(), &dir, None, false, &mut confirm)
            .await
            .expect("no hard error");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            out.code,
            crate::errors::EXIT_PRECONDITION,
            "a push racing a concurrent writer must refuse, not silently destroy: {}",
            out.text
        );
        assert!(out.text.contains("moved v"), "{}", out.text);
        assert!(out.text.contains("nothing written"), "{}", out.text);
        // MINOR 3: `confirm` already displayed the diff once (the closure above IS the
        // display, standing in for `interactive_confirm` writing it to stderr) — the
        // stale-generation refusal must not repeat it.
        assert!(
            !out.text.contains("config diff (durable v"),
            "confirm already showed the diff; the stale-refusal must not repeat it: {}",
            out.text
        );

        let after = src.load().await.unwrap();
        assert!(
            after.skills.iter().any(|s| s.name == survivor),
            "the concurrent writer's entity must survive an aborted push: {:?}",
            after.skills
        );
    }

    /// MINOR 3, the decline path: `confirm` returns false without ever seeing a
    /// concurrent write. The refusal must still say "refused" but must NOT repeat the
    /// diff `confirm` already displayed.
    #[cfg_attr(
        not(have_database_url),
        ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
    )]
    #[tokio::test]
    async fn a_declined_push_refuses_without_repeating_the_diff_text() {
        let Some(url) = db_url() else { return };
        let t = crate::test_tenant::TestTenant::new(&url).await;
        let src = t.stores().config;
        let a = format!("decline-{}", uuid::Uuid::new_v4());
        src.store_and_bump(&cfg(vec![skill(&a, "x")]))
            .await
            .unwrap();

        let dir = empty_config_dir(); // removes everything -> requires confirmation
        let mut confirm = |_text: &str| false; // the operator declines
        let out = push(&src, &no_paused_runs(), &dir, None, false, &mut confirm)
            .await
            .expect("no hard error");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(out.code, crate::errors::EXIT_PRECONDITION, "{}", out.text);
        assert!(out.text.contains("refused"), "{}", out.text);
        assert!(
            !out.text.contains("config diff (durable v"),
            "confirm already showed the diff; the decline outcome must not repeat it: {}",
            out.text
        );
    }

    /// MINOR 3, the `Apply` path (via `write_and_report` directly): `Apply` never calls
    /// `confirm`, so `text` must survive into the outcome — including on a
    /// stale-generation refusal, which is deliberately forced here (rather than raced)
    /// with an impossible `current_v`, so the assertion holds regardless of any
    /// concurrent activity from other tests sharing the same durable generation.
    #[cfg_attr(
        not(have_database_url),
        ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
    )]
    #[tokio::test]
    async fn write_and_report_keeps_the_diff_text_when_confirm_was_never_called() {
        let Some(url) = db_url() else { return };
        let t = crate::test_tenant::TestTenant::new(&url).await;
        let src = t.stores().config;
        let text = "config diff (durable vX -> ./cfg):\n  - skill  gone\n".to_string();
        let out = write_and_report(&src, &cfg(vec![]), u64::MAX, Some(&text))
            .await
            .unwrap();
        assert_eq!(out.code, crate::errors::EXIT_PRECONDITION, "{}", out.text);
        assert!(out.text.contains("moved v"), "{}", out.text);
        assert!(
            out.text.contains("config diff (durable vX"),
            "the Apply path never calls confirm, so a refusal must still show the diff: {}",
            out.text
        );
    }

    /// MINOR 3, the confirmed-write path (via `write_and_report` directly): the
    /// counterpart of the test above — `None` means `confirm` already displayed the
    /// diff, so neither a success NOR a refusal may repeat it. Forced with an
    /// impossible `current_v`, same rationale as above.
    #[cfg_attr(
        not(have_database_url),
        ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
    )]
    #[tokio::test]
    async fn write_and_report_omits_the_diff_text_when_confirm_already_showed_it() {
        let Some(url) = db_url() else { return };
        let t = crate::test_tenant::TestTenant::new(&url).await;
        let src = t.stores().config;
        let out = write_and_report(&src, &cfg(vec![]), u64::MAX, None)
            .await
            .unwrap();
        assert_eq!(out.code, crate::errors::EXIT_PRECONDITION, "{}", out.text);
        assert!(out.text.contains("moved v"), "{}", out.text);
        assert!(out.text.contains("nothing written"), "{}", out.text);
        assert!(
            !out.text.contains("config diff (durable v"),
            "confirm already showed the diff; the outcome must not repeat it: {}",
            out.text
        );
    }

    /// SP-DATA-4.1 Task 1: a genuine first-ever push, through the REAL `push` caller
    /// path, against a database where the `config_versions` row is absent (not merely
    /// "at generation 0" — genuinely no row, the actual bootstrap state). `push` reads
    /// `version()` (which reports `Some(0)` for an absent row, same as any other
    /// generation), decides `Apply` since nothing durable exists to diff against, and
    /// `write_and_report` calls `store_and_bump_if(cfg, 0)`. This must land — not
    /// report a false CAS miss — proving `store_and_bump_if`'s first-push handling is
    /// reachable and correct through the caller, not just unit-tested in isolation in
    /// `orchestrator-store`.
    #[cfg_attr(
        not(have_database_url),
        ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
    )]
    #[tokio::test]
    async fn a_genuine_first_push_lands_through_the_real_push_path_when_the_row_is_absent() {
        let Some(url) = db_url() else { return };
        let t = crate::test_tenant::TestTenant::new(&url).await;
        // A fresh tenant has never published: no `registry` component in its config_versions.
        let src = t.stores().config;
        assert_eq!(
            src.version().await.unwrap(),
            Some(0),
            "an absent row reports generation 0, indistinguishable from a real v0"
        );

        let first = format!("first-{}", uuid::Uuid::new_v4());
        let dir = empty_config_dir();
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        std::fs::write(
            dir.join("skills").join(format!("{first}.md")),
            format!("---\nname: {first}\n---\nbody"),
        )
        .unwrap();

        let mut always_yes = |_: &str| true;
        let out = push(&src, &no_paused_runs(), &dir, None, true, &mut always_yes)
            .await
            .expect("no hard error");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            out.code,
            crate::errors::EXIT_OK,
            "a genuine first push must land, not refuse on a false CAS miss: {}",
            out.text
        );
        assert!(
            out.text.contains("pushed: config now at v1"),
            "the very first push must land at generation 1: {}",
            out.text
        );
        let (after, after_v) = src.load_versioned().await.unwrap();
        assert_eq!(after_v, Some(1));
        assert!(after.skills.iter().any(|s| s.name == first));
    }

    /// AC3 + AC4 against a live database. These are the three claims the pure `plan_push`
    /// tests structurally cannot make, because each one is about whether the DATABASE
    /// changed — and each covers a `push` branch nothing else reaches: the validation gate
    /// ahead of step 2, the declined-removal exit (the test above asserts its TEXT, not
    /// that the rows survived), and `write_and_report`'s success arm (both of its own
    /// tests force the refusal arm with an impossible `current_v`, so the write itself was
    /// never exercised end to end).
    #[cfg_attr(
        not(have_database_url),
        ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
    )]
    #[tokio::test]
    async fn a_push_validates_then_refuses_then_applies_against_a_live_database() {
        let Some(url) = db_url() else { return };
        let t = crate::test_tenant::TestTenant::new(&url).await;
        let src = t.stores().config;

        // Seed a known durable state: a push is replace-all, so after this the durable
        // config IS exactly this one skill, whatever other tests left behind.
        let seeded = format!("seed-{}", uuid::Uuid::new_v4());
        let v0 = src
            .store_and_bump(&cfg(vec![skill(&seeded, "body")]))
            .await
            .unwrap();

        // 1. VALIDATION REFUSES BEFORE WRITING. A `chains.json` with a duplicate
        //    (area, kind) LOADS fine but does not assemble, so the refusal has to come
        //    from `push`'s own `Registry::from_config` gate — which sits ahead of the
        //    snapshot read, let alone the write. `yes = true` so nothing else could
        //    refuse it.
        let bad = empty_config_dir();
        std::fs::write(
            bad.join("chains.json"),
            r#"[{"area":"research","kind":"reasoning","chain":"a"},
                {"area":"research","kind":"reasoning","chain":"b"}]"#,
        )
        .unwrap();
        let mut always_yes = |_: &str| true;
        let err = push(&src, &no_paused_runs(), &bad, None, true, &mut always_yes)
            .await
            .expect_err("a config that does not assemble must be refused");
        std::fs::remove_dir_all(&bad).ok();
        assert_eq!(err.code, crate::errors::EXIT_ERROR, "{}", err.message);
        assert!(err.message.contains("does not assemble"), "{}", err.message);
        assert_eq!(
            src.version().await.unwrap(),
            Some(v0),
            "an invalid push must not advance the generation"
        );

        // 2. AN UNCONFIRMED REMOVAL WRITES NOTHING — neither content nor generation.
        let empty = empty_config_dir();
        let mut always_no = |_: &str| false;
        let refused = push(&src, &no_paused_runs(), &empty, None, false, &mut always_no)
            .await
            .expect("a declined push is not a hard error");
        assert_eq!(
            refused.code,
            crate::errors::EXIT_PRECONDITION,
            "{}",
            refused.text
        );
        let (survived, survived_v) = src.load_versioned().await.unwrap();
        assert_eq!(
            survived_v,
            Some(v0),
            "a refused push must not advance the generation"
        );
        assert!(
            survived.skills.iter().any(|s| s.name == seeded),
            "a refused push must not delete content: {:?}",
            survived.skills
        );

        // 3. THE SAME REMOVAL, CONFIRMED, LANDS AND BUMPS EXACTLY ONCE.
        let applied = push(
            &src,
            &no_paused_runs(),
            &empty,
            None,
            false,
            &mut always_yes,
        )
        .await
        .expect("a confirmed push is not a hard error");
        std::fs::remove_dir_all(&empty).ok();
        assert_eq!(applied.code, crate::errors::EXIT_OK, "{}", applied.text);
        assert!(
            applied
                .text
                .contains(&format!("pushed: config now at v{}", v0 + 1)),
            "the operator is told the new generation: {}",
            applied.text
        );
        let (after, after_v) = src.load_versioned().await.unwrap();
        assert_eq!(
            after_v,
            Some(v0 + 1),
            "a successful push bumps exactly once, not twice"
        );
        assert!(
            after.skills.is_empty(),
            "the confirmed removal actually landed: {:?}",
            after.skills
        );
    }

    /// WHOLE-SLICE FIX 1, the WIRING half. `plan_push`'s paused-run arm is only reachable
    /// if `push` actually asks the scheduler store — a `push` that always passed 0 would
    /// leave every pure test above green while the real command still stranded runs
    /// silently. So this drives the real `push`: durable state empty, incoming adds one
    /// chain binding (a PURE ADDITION — `d.requires_confirmation()` is false, the old code
    /// went straight to `Apply` and wrote), against a store holding one paused run.
    ///
    /// It asserts three things the pure tests cannot: that the prompt happened at all,
    /// that the text the operator saw named the strand risk, and that declining left the
    /// generation where it was.
    #[cfg_attr(
        not(have_database_url),
        ignore = "needs a Postgres at $DATABASE_URL; see README, Postgres-backed tests"
    )]
    #[tokio::test]
    async fn a_pure_addition_prompts_and_names_the_paused_runs_it_would_strand() {
        let Some(url) = db_url() else { return };
        let t = crate::test_tenant::TestTenant::new(&url).await;
        let src = t.stores().config;
        let v0 = src.store_and_bump(&cfg(vec![])).await.unwrap();

        // A single chain binding: pure JSON (no frontmatter), assembles fine on its own,
        // and adds exactly one entity against the empty durable state.
        let dir = empty_config_dir();
        std::fs::write(
            dir.join("chains.json"),
            r#"[{"area":"research","kind":"reasoning","chain":"a"}]"#,
        )
        .unwrap();

        // One paused run, in-memory: this test is about `push` READING the count, not
        // about the Postgres scheduler store (covered by its own suite).
        let store = no_paused_runs();
        let run = orchestrator_core::RunId(uuid::Uuid::new_v4());
        let now = chrono::Utc::now();
        store
            .enqueue(run, &orchestrator_core::Graph { nodes: vec![] }, now)
            .await
            .unwrap();
        store
            .record_paused(run, Some(now), "quota: rate limited")
            .await
            .unwrap();

        let mut shown: Option<String> = None;
        let mut decline = |text: &str| {
            shown = Some(text.to_string());
            false
        };
        let out = push(&src, &store, &dir, None, false, &mut decline)
            .await
            .expect("no hard error");
        std::fs::remove_dir_all(&dir).ok();

        let prompt = shown.expect(
            "a pure ADDITION with a paused run must PROMPT — this is the whole finding: the \
             removal-only guard let it apply silently and the run then failed terminally on \
             its next wake",
        );
        assert!(
            prompt.contains("1 run(s) are currently paused"),
            "the prompt must disclose the count it read from the store: {prompt}"
        );
        assert!(
            prompt.contains("terminally FAIL"),
            "and the consequence: {prompt}"
        );
        assert!(
            prompt.contains("+ chain"),
            "…while still showing the addition itself: {prompt}"
        );
        assert_eq!(out.code, crate::errors::EXIT_PRECONDITION, "{}", out.text);
        assert_eq!(
            src.version().await.unwrap(),
            Some(v0),
            "a declined push must not advance the generation"
        );
    }
}

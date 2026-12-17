//! The agentiflow entry point: [`run_agentiflow`] validates a definition,
//! lays out a run directory, wires the envelope to a `run_agent`-backed lead,
//! runs it to a stop, and persists the result.
//!
//! # Run-directory layout
//!
//! ```text
//! <global>/agentiflows/<id>/
//!   agentiflow.json            AgentiflowRecord, rewritten atomically (tmp + rename):
//!                              written `running` at start, refreshed with the live spend
//!                              as each round ends, and finalized at the stop
//!   agentiflow.yaml            the definition this run was started from (written once, atomically)
//!   events.jsonl               append-only event log (shape below)
//!   usage.jsonl                the lead's usage ledger (one row per LLM call; metered
//!                              with the units' own ledgers against `budget.usd` / `budget.tokens`)
//!   lead/transcript.r<N>.jsonl the lead's transcript for round N
//!   steering/*.json            the operator's control queue (OperatorQueue rooted at the run dir)
//!   log.jsonl                  the message space's log (operator messages included)
//!   participants.jsonl         who joined the space (the lead as the flow starts)
//!   board/                     the coordination board (posts, claims, directives)
//!   mailboxes/<participant>/   per-participant inboxes
//! ```
//!
//! `log.jsonl`, `board/` and `mailboxes/` are created lazily by the stores on
//! first write.
//! The lead reaches them through its `board.*` / `msg.send` tools (unless the
//! agentiflow sets `messaging: false`) and reads them back each turn
//! through the inbox / standing-directive collectors.
//!
//! The lead's configured base transcript path is `lead/transcript.jsonl`; the
//! driver writes one file per round beside it (`transcript.r0.jsonl`, ...)
//! because the runner truncates a transcript when a run starts.
//!
//! # Pooled evidence scope
//!
//! All evidence this run produces (findings, assets, coverage) pools under ONE
//! coverage target inside the workspace:
//! `CoveragePaths::new(&workspace, &target_id(&workspace, &id))`, i.e.
//! `<workspace>/.rupu/coverage/<target_id>/`. The agentiflow id is the scope
//! name, so two runs never share a target, and the envelope's goal / coverage
//! evaluation reads exactly the evidence this run's lead and units write.
//!
//! # `events.jsonl`
//!
//! One JSON object per line, appended as things happen. Every line has `ts`
//! (RFC 3339, from the run's injected clock) and `kind`; the rest depends on
//! the kind:
//!
//! - `run_started`: `id`, `name`, `goals` (count), `engagement_profiles`
//! - `round`: written when a lead round FINISHES. `round` (zero-based index),
//!   `budget` (`ok` / `soft` / `hard:<dimension>`), `converge` (bool),
//!   `goals_met` / `goals_total` (as the round began), `steering` (the operator
//!   messages the round's prompt recapped), `outcome` (`yielded` / `turn_budget_hit` / `error`), `error`
//!   when the outcome is `error`, and `spent_usd` / `spent_tokens` (the run's
//!   cumulative metered spend as the round ended: the lead's ledger plus every
//!   launched unit's; see "Budget enforcement" on [`run_agentiflow`])
//! - `run_stopped`: `stop_reason` (a stable code, see [`AgentiflowRecord`]),
//!   `detail` (human text), `rounds`, `goals` (`id` / `met` / `current` /
//!   `target`), `summary`, and the final `spent_usd` / `spent_tokens`
//!
//! A run whose coordinator died without writing its own `run_stopped` gets one
//! from the orphan reaper (`reap_orphaned_agentiflows`): same shape, with
//! `stop_reason` / `detail` `orphaned: coordinator pid <p> not running`. So does
//! a run an operator hard-stops (`rupu agentiflow stop --now`, via `hard_stop`):
//! the coordinator is killed without running any cleanup, so the stop writes it,
//! with `stop_reason` `operator_stop:now` and `detail` `operator hard stop
//! (--now)`. Both go through `finalize_failed`.
//!
//! The log is deliberately local and minimal: a best-effort append. A failed
//! append is logged (`tracing::warn!`) and never stops the run; the durable
//! state of record is `agentiflow.json`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};
use rupu_config::PricingConfig;
use rupu_coverage::{target_id, ActiveSet, CoveragePaths};
use rupu_providers::model_limits::ModelLimits;
use rupu_runtime::assembly::RunAssembler;
use rupu_runtime::RunTriggerSource;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::budget::{parse_duration, Budget, BudgetStage, UsageSource};
use crate::collectors::roster_collector;
use crate::def::{AgentiflowDef, WorkflowsSpec};
use crate::envelope::{
    Envelope, EnvelopeConfig, EnvelopeOutcome, LeadDriver, RoundContext, RoundOutcome, StopReason,
};
use crate::error::AgentiflowError;
use crate::lead::{LeadConfig, RunAgentLeadDriver};
use crate::operator::OperatorQueue;
use crate::status::{BudgetProbe, FlowStatus};
use crate::usage::{usd_is_priceable, LedgerUsageSource};

/// `agentiflow.json`, the durable record of one run.
const RECORD_FILE: &str = "agentiflow.json";
/// `agentiflow.yaml`, the snapshot of the definition a run was started from.
/// It is the re-serialized parsed definition (comments and key order are not
/// preserved), so a run stays inspectable even if the on-disk definition is
/// later edited or removed.
const DEF_FILE: &str = "agentiflow.yaml";
const EVENTS_FILE: &str = "events.jsonl";
/// Turns the lead may take per round when the definition does not say.
const DEFAULT_LEAD_MAX_TURNS: u32 = 50;

/// One goal's status as of the last evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalStatus {
    pub id: String,
    pub met: bool,
    pub current: u64,
    pub target: u64,
}

/// The persisted record of an agentiflow run (`<run dir>/agentiflow.json`).
///
/// `status` is `running` from the moment the run directory is laid out,
/// `completed` once the envelope reached a stop (whatever the reason: the
/// reason is `stop_reason`), or `failed` if the run could not start.
///
/// `stop_reason` is a stable snake_case code: `goals_met`,
/// `coverage_reached`, `budget_exhausted:<dimension>`, `operator_stop`,
/// `ceiling`; for a `failed` run it is `error: <message>`,
/// `orphaned: coordinator pid <p> not running` when the orphan reaper found the
/// coordinator dead, or `operator_stop:now` when an operator hard-stopped it.
///
/// `spent_usd` / `spent_tokens` are the run's metered spend (the same meter
/// `budget.usd` / `budget.tokens` are enforced against): refreshed as each
/// round ends, so a `running` record shows the spend as of the last finished
/// round, and final once the run has stopped. `spent_usd` is `None` until the
/// run has metered anything, and on a record written before metering existed;
/// a model with no price counts as `$0` in it. Both default when absent, so
/// older records still parse.
///
/// `runner_pid` is the process executing the run (the coordinator: under
/// `--detach` that is the detached child, not the shell that launched it),
/// stamped when the record is first written `running` and cleared once the run
/// reaches a terminal status. It is what the orphan reaper checks for liveness
/// and what `agentiflow stop` signals. `None` on a record written before pids
/// were recorded, which a reaper reads as "owner unknown", never "dead".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentiflowRecord {
    pub id: String,
    pub name: String,
    pub engagement_profiles: Vec<String>,
    pub trigger: RunTriggerSource,
    pub status: String,
    pub stop_reason: Option<String>,
    pub rounds: u32,
    pub goals: Vec<GoalStatus>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// Human codename; minted by the daemon (Plan 4), `None` before then.
    pub codename: Option<String>,
    /// USD spent so far, priced through the layered `[pricing]` config. `None`
    /// until the run has metered (and on records that predate it).
    #[serde(default)]
    pub spent_usd: Option<f64>,
    /// Billable (input + output) tokens spent so far.
    #[serde(default)]
    pub spent_tokens: u64,
    /// The pid of the process running this agentiflow (`None` once it has
    /// finished, and on records that predate it).
    #[serde(default)]
    pub runner_pid: Option<u32>,
}

impl AgentiflowRecord {
    /// Atomically write this record to `<run_dir>/agentiflow.json`: the JSON
    /// goes to a sibling temp file which is then renamed over the target, so
    /// a reader sees the old record or the new one, never a torn write.
    pub fn write(&self, run_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(run_dir)?;
        let tmp = run_dir.join(format!(".{RECORD_FILE}.tmp"));
        let mut bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, run_dir.join(RECORD_FILE)).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }

    /// Read `<run_dir>/agentiflow.json` back.
    pub fn read(run_dir: &Path) -> std::io::Result<Self> {
        let raw = std::fs::read(run_dir.join(RECORD_FILE))?;
        serde_json::from_slice(&raw).map_err(std::io::Error::other)
    }
}

/// Atomically write the definition snapshot `<run_dir>/agentiflow.yaml`: the
/// YAML goes to a sibling temp file which is then renamed over the target, so
/// a reader sees no file or a whole one, never a torn write.
fn write_def_snapshot(run_dir: &Path, def: &AgentiflowDef) -> Result<(), AgentiflowError> {
    let yaml = serde_yaml::to_string(def)?;
    std::fs::create_dir_all(run_dir)?;
    let tmp = run_dir.join(format!(".{DEF_FILE}.tmp"));
    std::fs::write(&tmp, yaml)?;
    std::fs::rename(&tmp, run_dir.join(DEF_FILE)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        AgentiflowError::Io(e)
    })
}

/// `<global>/agentiflows`: the directory holding every run's directory.
pub fn agentiflow_dir(global: &Path) -> PathBuf {
    global.join("agentiflows")
}

/// A fresh agentiflow id (`af_<ULID>`). The caller mints it so it can show
/// the operator the id before the run starts.
pub fn new_run_id() -> String {
    format!("af_{}", ulid::Ulid::new())
}

/// The caller-resolved lead: its agent file, and where its rounds' provider
/// comes from. (`rupu agentiflow run` loads the lead's agent file -- Plan
/// 4-1; tests hand in a mock provider.)
pub struct LeadInputs {
    /// The lead's agent. Its `tools:` is the lead's grant exactly (the runner
    /// offers what it names): the launch site passes what the file declares,
    /// absent = `Some(vec![])`, which grants no builtins/MCP tools. The
    /// origin's grant (`origin:flow_lead`) adds the board / mailbox, status
    /// and roster tools and `findings.report`, the engagement's adds
    /// `assets.mark`, and the launch tools are injected, so an empty list
    /// does not mean the lead is toolless.
    pub agent: rupu_agent::AgentSpec,
    /// [`LeadProvider::Assembled`] in production.
    pub provider: crate::lead::LeadProvider,
}

/// Everything [`run_agentiflow`] needs.
pub struct RunAgentiflowOpts {
    pub def: AgentiflowDef,
    /// The workspace the evidence is pooled in and the lead's tools run in.
    pub workspace: PathBuf,
    /// The rupu global dir; the run directory lives under it.
    pub global: PathBuf,
    /// The resolved engagement profiles (`def.resolve_profiles`).
    pub active: ActiveSet,
    /// When the run began: the zero of the budget's and ceiling's wall clock.
    pub started: DateTime<Utc>,
    /// The injected clock.
    pub now: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    /// What the lead's rounds are assembled with: the layered config, SCM
    /// registry, `[findings]` base, capture backend and the run's customer
    /// (which every round's transcript records). The run adds its
    /// engagement to the findings base.
    pub assembler: RunAssembler,
    /// The workspace's record id (`rupu_workspace::upsert`).
    pub workspace_id: String,
    pub lead: LeadInputs,
    /// This run's id (see [`new_run_id`]). Must be a safe path component.
    pub run_id: String,
    /// How the lead's process children (`dispatch {kind: agent | workflow}`)
    /// run. `None` is production: detached `rupu run` / `rupu workflow run`
    /// processes of the running binary ([`rupu_launch::Subprocess`]). A test
    /// injects a scripted backend here.
    pub process_backend: Option<Arc<dyn rupu_launch::ProcessBackend>>,
    /// The lead's workflow-authoring capability: which provider/model writes a
    /// new workflow and a factory minting a provider for each generation call.
    /// Built by the launch site exactly as `make_provider` is (`rupu agentiflow
    /// run` builds both, Plan 4-1; tests inject a mock). `None` disables
    /// `workflows.generate` entirely: the lead is not even offered the tool --
    /// the CLI passes `None` when the generating provider has no credential or
    /// cannot be built synchronously (Anthropic OAuth).
    pub generation: Option<crate::lead::GenerationCapability>,
    /// The layered `[pricing]` config (with its `provider_kinds` attached): what
    /// prices the ledgers' tokens for `budget.usd`. A model with no price here
    /// (or in the built-in table) counts as `$0`; when the LEAD's own model is
    /// unpriced, `budget.usd` is not enforced at all (see [`run_agentiflow`]).
    pub pricing: PricingConfig,
}

/// A run id becomes a directory name and an evidence scope name, so it must
/// not be able to name anything but a direct child of `agentiflows/`.
fn validate_run_id(id: &str) -> Result<(), AgentiflowError> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(AgentiflowError::Invalid(format!(
            "run id `{id}` must be 1-128 characters of [A-Za-z0-9_-]"
        )))
    }
}

/// Whether anything but an operator `stop` can end this flow: a required
/// goal, a coverage target, a cap on the budget, or a round / wall-clock
/// ceiling.
///
/// A budget cap counts only if it can actually fire: `wall_clock`, `rounds`
/// and `tokens` always can (the [`LedgerUsageSource`] meters tokens from the
/// ledgers), but `usd` only when the lead's model is priceable
/// (`usd_priceable`; see [`enforced_budget`]). A flow bounded only by a usd cap
/// nothing can price is, honestly, unbounded.
fn has_automatic_terminator(def: &AgentiflowDef, usd_priceable: bool) -> bool {
    def.goals.iter().any(|g| g.required)
        || def.coverage.is_some()
        || def.budget.as_ref().is_some_and(|b| {
            b.wall_clock.is_some()
                || b.rounds.is_some()
                || b.tokens.is_some()
                || (usd_priceable && b.usd.is_some())
        })
        || def
            .round
            .as_ref()
            .and_then(|r| r.ceiling.as_ref())
            .is_some_and(|c| c.rounds.is_some() || c.wall_clock.is_some())
}

/// The workflow ids the lead's roster index names. A listed pool is taken as
/// written; `workflows: all` is resolved against the catalog as it stands at
/// run start (a workflow added mid-run is not indexed, though `workflows.list`
/// still shows it).
fn pool_workflow_ids(spec: &WorkflowsSpec, catalog: &dyn rupu_tools::CatalogPort) -> Vec<String> {
    match spec {
        WorkflowsSpec::List(ids) => ids.clone(),
        WorkflowsSpec::All(_) => catalog.workflows().into_iter().map(|w| w.id).collect(),
    }
}

/// The lead's view of the flow's launcher: a round ending is not the lead
/// ending, so its `finish` does nothing — units dispatched in one round are
/// joined in a later one. The flow stops the unjoined ones when it winds
/// down ([`run_agentiflow`]).
struct AcrossRounds {
    launcher: Arc<rupu_launch::RunLauncher>,
    /// The lead's current round; each child's `started` line records it.
    round: Arc<AtomicU32>,
}

#[async_trait::async_trait]
impl rupu_tools::Launcher for AcrossRounds {
    async fn check(
        &self,
        req: &rupu_tools::ChildRequest,
        from: &rupu_tools::ToolContext,
    ) -> Result<(), rupu_tools::LaunchError> {
        self.launcher.check(req, from).await
    }

    async fn launch(
        &self,
        req: rupu_tools::ChildRequest,
        from: &rupu_tools::ToolContext,
    ) -> Result<rupu_tools::ChildHandle, rupu_tools::LaunchError> {
        self.launcher
            .launch_in_round(req, from, Some(self.round.load(Ordering::Relaxed)))
            .await
    }

    async fn join(
        &self,
        from: &rupu_tools::RunIdentity,
        which: rupu_tools::JoinSet,
        timeout: std::time::Duration,
        until: rupu_tools::Until,
    ) -> Vec<rupu_tools::ChildStatus> {
        self.launcher.join(from, which, timeout, until).await
    }

    async fn finish(&self, _from: &rupu_tools::RunIdentity, _how: rupu_tools::ParentEnd) {}

    fn children(&self, from: &rupu_tools::RunIdentity) -> Vec<rupu_tools::ChildStatus> {
        self.launcher.children(from)
    }
}

/// The budget the envelope enforces: the definition's, minus a `usd` cap the
/// run cannot price.
///
/// A usd cap on spend nothing can price would read `$0` forever and never fire,
/// so it is dropped from the enforcer rather than passed in as a dimension that
/// merely looks active (`run_agentiflow` warns about it at launch). Every other
/// dimension is enforced as written.
fn enforced_budget(budget: Option<&Budget>, usd_priceable: bool) -> Budget {
    let mut b = budget.cloned().unwrap_or_default();
    if !usd_priceable {
        b.usd = None;
    }
    b
}

/// The lead's round-0 mission text: each goal's objective, the coverage
/// target if there is one, falling back to the definition's description.
fn mission_objective(def: &AgentiflowDef) -> String {
    let mut lines: Vec<String> = def
        .goals
        .iter()
        .map(|g| format!("- {}: {}", g.id, g.objective.trim()))
        .collect();
    if let Some(c) = &def.coverage {
        lines.push(format!(
            "- coverage: reach {:.0}% of the discovered assets{}",
            c.reach * 100.0,
            c.depth
                .as_deref()
                .map(|d| format!(" at depth `{d}` or deeper"))
                .unwrap_or_default()
        ));
    }
    if lines.is_empty() {
        return def.description.clone().unwrap_or_else(|| def.name.clone());
    }
    lines.join("\n")
}

/// A stable machine code for a stop reason (what `stop_reason` persists).
fn stop_code(stop: &StopReason) -> String {
    match stop {
        StopReason::GoalsMet => "goals_met".into(),
        StopReason::CoverageReached => "coverage_reached".into(),
        StopReason::BudgetExhausted { dimension } => format!("budget_exhausted:{dimension}"),
        StopReason::OperatorStop => "operator_stop".into(),
        StopReason::Ceiling => "ceiling".into(),
    }
}

fn goal_statuses(outcome: &EnvelopeOutcome) -> Vec<GoalStatus> {
    outcome
        .goals
        .iter()
        .map(|g| GoalStatus {
            id: g.id.clone(),
            met: g.met,
            current: g.current,
            target: g.target,
        })
        .collect()
}

/// The best-effort `events.jsonl` appender (shape in the module docs). The
/// orphan reaper and the operator's hard stop append their terminal
/// `run_stopped` through the same writer (via `finalize_failed`), so there is
/// one event shape and one append path.
pub(crate) struct EventLog {
    path: PathBuf,
}

impl EventLog {
    /// The log of the run in `run_dir` (`<run_dir>/events.jsonl`).
    pub(crate) fn new(run_dir: &Path) -> Self {
        Self {
            path: run_dir.join(EVENTS_FILE),
        }
    }

    pub(crate) fn emit(&self, ts: DateTime<Utc>, kind: &str, fields: Value) {
        let mut line = serde_json::Map::new();
        line.insert(
            "ts".into(),
            Value::String(ts.to_rfc3339_opts(SecondsFormat::Millis, true)),
        );
        line.insert("kind".into(), Value::String(kind.into()));
        if let Value::Object(extra) = fields {
            line.extend(extra);
        }
        if let Err(e) = self.append(&Value::Object(line)) {
            tracing::warn!(path = %self.path.display(), error = %e, kind, "could not append agentiflow event");
        }
    }

    fn append(&self, line: &Value) -> std::io::Result<()> {
        let mut buf = serde_json::to_vec(line).map_err(std::io::Error::other)?;
        buf.push(b'\n');
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        // One `write_all` of the whole line: an appended write this small is
        // not interleaved with another writer's.
        f.write_all(&buf)
    }
}

fn budget_label(b: &BudgetStage) -> String {
    match b {
        BudgetStage::Ok => "ok".into(),
        BudgetStage::Soft => "soft".into(),
        BudgetStage::Hard { dimension } => format!("hard:{dimension}"),
    }
}

/// What a run has spent, as the budget meter reads it right now.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Spend {
    usd: f64,
    tokens: u64,
}

impl Spend {
    /// Read the meter. Infallible by construction: the ledger fold skips
    /// whatever it cannot read, so recording spend can never fail a round or
    /// the run.
    fn read(usage: &dyn UsageSource) -> Self {
        Self {
            usd: usage.spent_usd(),
            tokens: usage.spent_tokens(),
        }
    }

    /// Stamp this spend onto `record`.
    fn stamp(self, record: &mut AgentiflowRecord) {
        record.spent_usd = Some(self.usd);
        record.spent_tokens = self.tokens;
    }
}

/// Most characters of a lead's decision kept on a `round` event.
const DECISION_CAP: usize = 600;

/// `text` trimmed and capped at [`DECISION_CAP`] characters: cut on a char
/// boundary at the last whitespace before the cap (or at the cap when there is
/// none), with `…` appended when anything was cut.
pub fn decision_excerpt(text: &str) -> String {
    let text = text.trim();
    let Some((cap, _)) = text.char_indices().nth(DECISION_CAP) else {
        return text.to_string();
    };
    let head = &text[..cap];
    // A cap that falls exactly before whitespace already ends on a word.
    let cut = if text[cap..].starts_with(char::is_whitespace) {
        head
    } else {
        head.rfind(char::is_whitespace).map_or(head, |i| &head[..i])
    };
    format!("{}\u{2026}", cut.trim_end())
}

/// Wraps the real lead driver to write a `round` event, and refresh the
/// record's spend, as each round ends. The envelope owns the round loop and
/// has no hook of its own, so both are recorded at the one seam every round
/// passes through.
struct RecordingLead<'a> {
    inner: RunAgentLeadDriver,
    events: &'a EventLog,
    now: &'a (dyn Fn() -> DateTime<Utc> + Send + Sync),
    /// Published as each round begins, for the lead's `budget.status` tool.
    round: Arc<AtomicU32>,
    /// The meter the envelope enforces the budget against: read as each round
    /// ends for the `round` event and the record.
    usage: Arc<dyn UsageSource>,
    /// The run's own copy of its record (still `running`), refreshed with the
    /// live spend after each round so `rupu agentiflow status` can show it
    /// while the run is going.
    record: AgentiflowRecord,
    run_dir: &'a Path,
}

impl LeadDriver for RecordingLead<'_> {
    fn run_round(&mut self, ctx: &RoundContext) -> RoundOutcome {
        self.round.store(ctx.round, Ordering::Relaxed);
        let started_at = (self.now)();
        let out = self.inner.run_round(ctx);
        let d = &ctx.digest;
        let (outcome, error) = match &out {
            RoundOutcome::Yielded => ("yielded", None),
            RoundOutcome::TurnBudgetHit => ("turn_budget_hit", None),
            RoundOutcome::Error(e) => ("error", Some(e.as_str())),
        };
        let spend = Spend::read(&*self.usage);
        let mut fields = json!({
            "round": ctx.round,
            "budget": budget_label(&d.budget),
            "converge": d.converge,
            "goals_met": d.goals.iter().filter(|g| g.met).count(),
            "goals_total": d.goals.len(),
            "steering": d.operator_messages.len(),
            "outcome": outcome,
            "spent_usd": spend.usd,
            "spent_tokens": spend.tokens,
            "started_at": started_at.to_rfc3339_opts(SecondsFormat::Millis, true),
            // The assessment this round started from; the round's own result
            // is read from the next round's `goals` (or the record's).
            "goals": d.goals.iter().map(|g| json!({
                "id": g.id,
                "met": g.met,
                "current": g.current,
            })).collect::<Vec<_>>(),
        });
        if let Some(obj) = fields.as_object_mut() {
            if let Some(decision) = self.inner.last_decision() {
                obj.insert(
                    "decision".into(),
                    Value::String(decision_excerpt(&decision)),
                );
            }
            if !d.warnings.is_empty() {
                obj.insert("warnings".into(), json!(d.warnings));
            }
        }
        if let (Some(e), Some(obj)) = (error, fields.as_object_mut()) {
            obj.insert("error".into(), Value::String(e.to_string()));
        }
        self.events.emit((self.now)(), "round", fields);
        // Best-effort, like the event: the final record carries the totals.
        spend.stamp(&mut self.record);
        if let Err(e) = self.record.write(self.run_dir) {
            tracing::warn!(
                id = %self.record.id,
                error = %e,
                "could not refresh the agentiflow record's spend"
            );
        }
        out
    }
}

/// What [`check_definition`] parsed out of a definition.
struct Checked {
    ceiling_wall_clock: Option<chrono::Duration>,
    ceiling_rounds: Option<u32>,
    per_round_max_turns: u32,
}

/// Everything about the definition that can be rejected without touching the
/// disk. `run_agentiflow` runs it before it claims the run's execution lease
/// (which creates the run directory), so a refused launch leaves nothing.
fn check_definition(def: &AgentiflowDef, active: &ActiveSet) -> Result<Checked, AgentiflowError> {
    def.validate(active)?;
    let ceiling = def.round.as_ref().and_then(|r| r.ceiling.as_ref());
    let ceiling_wall_clock = match ceiling.and_then(|c| c.wall_clock.as_deref()) {
        Some(w) => Some(
            parse_duration(w)
                .map_err(|e| AgentiflowError::Invalid(format!("round.ceiling.wall_clock: {e}")))?,
        ),
        None => None,
    };
    let ceiling_rounds = ceiling.and_then(|c| c.rounds);
    let per_round_max_turns = def
        .round
        .as_ref()
        .and_then(|r| r.lead_max_turns)
        .unwrap_or(DEFAULT_LEAD_MAX_TURNS);
    if per_round_max_turns == 0 {
        return Err(AgentiflowError::Invalid(
            "round.lead_max_turns must be at least 1".into(),
        ));
    }
    Ok(Checked {
        ceiling_wall_clock,
        ceiling_rounds,
        per_round_max_turns,
    })
}

/// Run an agentiflow to a stop and persist the result.
///
/// 1. Validates `def` against `active` (fail closed) and the run id, and
///    rejects an unparseable `round.ceiling.wall_clock` or a zero
///    `round.lead_max_turns`, all before touching the filesystem.
/// 2. Warns (`tracing::warn!`, never rejects) when nothing but an operator
///    `stop` can end the flow, and when `budget.usd` is set but cannot be
///    enforced (the lead's model has no price). Operator-only is a valid,
///    explicit mode.
/// 3. Lays out `<global>/agentiflows/<run_id>/` (see the module docs), writes
///    a `running` [`AgentiflowRecord`], and runs the envelope over the pooled
///    evidence scope with a [`RunAgentLeadDriver`] lead.
/// 4. On a stop, writes the final record (`completed`, with the stop reason,
///    round count, goal statuses and the final spend) and returns the
///    [`EnvelopeOutcome`].
///
/// # Threading
///
/// The lead driver owns a tokio runtime and `block_on`s it each round, so the
/// flow must not run on a thread that already has an ambient tokio runtime
/// (that panics, and so does dropping the driver's runtime there).
/// `run_agentiflow` therefore runs the whole flow on a dedicated OS thread and
/// blocks the caller until it finishes, which makes it safe to call from any
/// context: a plain thread, a sync fn, or `tokio::task::spawn_blocking`.
/// Because it blocks the calling thread for the life of the flow, an async
/// caller should invoke it from `spawn_blocking`, not inline on an executor
/// thread. A panic on the worker thread is re-raised on the caller.
///
/// # Budget enforcement
///
/// Every dimension is enforced. Spend is metered by a [`LedgerUsageSource`]
/// that folds the flow's own `<run dir>/usage.jsonl` once per round — the
/// lead's rows plus every launched unit's `rollup` copies, which each unit
/// process writes there besides its own ledger (deduped by row id):
///
/// - `budget.tokens` counts billable (input + output) tokens;
/// - `budget.usd` prices them through [`RunAgentiflowOpts::pricing`] per
///   `(provider, model)`. It is enforced only when the LEAD's own provider /
///   model is priceable. Otherwise the cap is dropped (it would read `$0`
///   forever), a warning says so, and `budget.tokens` / `budget.wall_clock` /
///   `budget.rounds` still apply. A unit on an unpriced model contributes `$0`
///   (warned once when first seen) while its tokens still count — so a usd cap
///   can under-count real spend when a dispatched unit runs a model nothing
///   prices. `rupu agentiflow status` names those models.
///
/// The lead's `budget.status` tool reads the same meter, enforced budget and
/// clock the envelope does (see [`BudgetProbe`]), so it reports exactly what
/// the next round's check will act on.
///
/// That meter is also what the run persists: each finished round carries the
/// cumulative `spent_usd` / `spent_tokens` on its `round` event and stamps them
/// on the `running` record (so `rupu agentiflow status` shows live spend), and
/// the `run_stopped` event and the final record carry the totals. Reading the
/// meter never fails a round or the run.
pub fn run_agentiflow(opts: RunAgentiflowOpts) -> Result<EnvelopeOutcome, AgentiflowError> {
    validate_run_id(&opts.run_id)?;
    check_definition(&opts.def, &opts.active)?;
    let run_dir = agentiflow_dir(&opts.global).join(&opts.run_id);
    #[cfg(unix)]
    let _unowned_lease = if rupu_runtime::managed_work::Context::current()?.is_none() {
        Some(rupu_runtime::managed_execution::ExecutionLease::claim(
            &agentiflow_dir(&opts.global),
            &opts.run_id,
        )?)
    } else {
        None
    };
    let entry = rupu_runtime::managed_execution::Entry::begin(
        "agentiflow_run",
        &opts.run_id,
        &run_dir,
        false,
    )?;
    let context = entry.as_ref().map(|entry| entry.context.clone());
    let monitor = entry.as_ref().map(|entry| {
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = stopped.clone();
        let watch = entry.context.cancellation_watch(&entry.owner)?;
        let run_dir = run_dir.clone();
        std::thread::Builder::new().name("managed-flow-cancel".into()).spawn(move || {
            while !signal.load(std::sync::atomic::Ordering::Acquire) {
                if watch.is_requested().unwrap_or(true) {
                    if let Err(error) = OperatorQueue::new(&run_dir).request_stop() {
                        tracing::warn!(%error, "managed agentiflow stop request could not be observed as queued");
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }).map(|thread| ManagedFlowCancel { stopped, thread: Some(thread) })
    }).transpose()?;
    let result = rupu_runtime::managed_work::scope_sync(context, || run_agentiflow_inner(opts));
    drop(monitor);
    if let Some(entry) = entry {
        entry.finish(if result.is_ok() {
            "completed"
        } else {
            "failed"
        })?;
    }
    result
}

struct ManagedFlowCancel {
    stopped: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for ManagedFlowCancel {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_agentiflow_inner(opts: RunAgentiflowOpts) -> Result<EnvelopeOutcome, AgentiflowError> {
    let RunAgentiflowOpts {
        def,
        workspace,
        global,
        active,
        started,
        now,
        assembler,
        workspace_id,
        lead,
        run_id: id,
        process_backend,
        generation,
        pricing,
    } = opts;

    // A thread-scoped tracing subscriber (a test's, say) does not follow the
    // flow to its worker thread, so carry the caller's dispatcher over.
    let dispatch = tracing::dispatcher::get_default(|d| d.clone());
    let managed_context = rupu_runtime::managed_work::Context::current()?;
    std::thread::scope(|s| {
        s.spawn(move || -> Result<EnvelopeOutcome, AgentiflowError> {
            rupu_runtime::managed_work::scope_sync(managed_context, || {
            let _log_scope = tracing::dispatcher::set_default(&dispatch);
            // The injected clock is shared: the envelope's round checks read it
            // and so does the lead's `budget.status` tool.
            let now: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync> = Arc::from(now);

            // ---- everything that can be rejected without touching the disk ----------
            // (`run_agentiflow` already checked it before claiming the run's
            // lease; this is where the parsed values come from.)
            let Checked {
                ceiling_wall_clock,
                ceiling_rounds,
                per_round_max_turns,
            } = check_definition(&def, &active)?;
            validate_run_id(&id)?;

            // `budget.usd` can only be enforced against spend that can be priced.
            // The lead's own model is what is known at launch (the units' models
            // are chosen by their agent files, in subprocesses).
            let (lead_provider, lead_model) = match &lead.provider {
                crate::lead::LeadProvider::Injected {
                    provider, model, ..
                } => (provider.clone(), model.clone()),
                crate::lead::LeadProvider::Assembled => {
                    assembler.resolve_provider_model(&lead.agent, &Default::default())
                }
            };
            let usd_priceable = usd_is_priceable(&pricing, &lead_provider, &lead_model);
            if !has_automatic_terminator(&def, usd_priceable) {
                tracing::warn!(
                    name = %def.name,
                    run_id = %id,
                    "agentiflow has no automatic terminator; it will run until an operator stop"
                );
            }
            if !usd_priceable && def.budget.as_ref().is_some_and(|b| b.usd.is_some()) {
                tracing::warn!(
                    name = %def.name,
                    run_id = %id,
                    provider = %lead_provider,
                    model = %lead_model,
                    "budget.usd cannot be enforced: there is no price for the lead's model, so \
                     its spend would read $0; add a [pricing.<provider>.\"<model>\"] entry. \
                     budget.tokens / budget.wall_clock / budget.rounds still apply"
                );
            }

            let crew = rupu_codename::crew_for(&id);
            let lead_codename = rupu_codename::Codename::crew_only(crew.clone())
                .child(rupu_codename::role_word(&lead.agent.name), None)
                .to_string();

            // ---- run directory ------------------------------------------------------
            let run_dir = agentiflow_dir(&global).join(&id);
            if run_dir.join(RECORD_FILE).exists() {
                return Err(AgentiflowError::Invalid(format!(
                    "agentiflow run `{id}` already exists at {}",
                    run_dir.display()
                )));
            }
            // `steering/` may already exist: an operator can queue a stop for a run
            // they were told the id of before it started.
            std::fs::create_dir_all(run_dir.join("lead"))?;

            // The definition snapshot lands before the record, so any run that
            // has an `agentiflow.json` also has the `agentiflow.yaml` it started from.
            write_def_snapshot(&run_dir, &def)?;

            let mut record = AgentiflowRecord {
                id: id.clone(),
                name: def.name.clone(),
                engagement_profiles: def.engagement_profiles.clone(),
                trigger: RunTriggerSource::Agentiflow,
                status: "running".into(),
                stop_reason: None,
                rounds: 0,
                goals: Vec::new(),
                started_at: started,
                ended_at: None,
                // The run's crew; the lead is its `<crew>/<role>`.
                codename: Some(crew.clone()),
                spent_usd: None,
                spent_tokens: 0,
                // This runs in the process that executes the run: under
                // `--detach` the detached child, i.e. the long-lived coordinator
                // the reaper and `stop` must signal, not the launching shell.
                runner_pid: Some(std::process::id()),
            };
            let caps = rupu_runtime::services::messaging::caps(&assembler.context().config);
            // The lead's coordination substrate: its bus on the file-backed board
            // and mailboxes under the run dir (the `board.*` / `msg.send` catalog
            // tools act through it), and the collectors that fold its inbox and
            // standing directives into each turn. "lead" is the lead's participant
            // id (the `to: "lead"` inbox other participants address). One bus for
            // the whole run, so the lead's claims persist across rounds.
            // The lead stays joined across its rounds; the run records it
            // leaving when the flow stops.
            let bus = Arc::new(
                rupu_fleet::Bus::open(&run_dir, rupu_fleet::address::LEAD)
                    .with_caps(caps)
                    .staying(),
            );
            // The lead joins before the record says `running`, so from then on
            // the operator reaches it, before its first round too. The
            // assembler replaces this preliminary member with the exact
            // Queue execution identity when each round is assembled.
            let member = rupu_fleet::Member {
                codename: Some(lead_codename.clone()),
                agent: lead.agent.name.clone(),
                run_id: id.clone(),
                work_execution_id: None,
                step_id: None,
                unit: None,
                kind: rupu_runtime::services::messaging::member_kind(
                    &rupu_runtime::Origin::FlowLead {
                        flow_id: id.clone(),
                        flow_dir: run_dir.clone(),
                        messaging_off: def.messaging_off(),
                    },
                    false,
                )
                .into(),
                parent_run_id: None,
                pid: Some(std::process::id()),
            };
            if let Err(e) = bus.join(member) {
                tracing::warn!(error = %e, "could not join the lead to the flow's message space");
            }
            let leave_failed = || {
                if let Err(e) = bus.leave("failed") {
                    tracing::warn!(error = %e, "could not record the lead leaving the flow's message space");
                }
            };
            if let Err(e) = record.write(&run_dir) {
                leave_failed();
                return Err(e.into());
            }

            // From here a failure must not leave the record claiming `running`.
            let fail = |record: &mut AgentiflowRecord, e: std::io::Error| -> AgentiflowError {
                leave_failed();
                record.status = "failed".into();
                record.stop_reason = Some(format!("error: {e}"));
                record.ended_at = Some(now());
                record.runner_pid = None;
                if let Err(werr) = record.write(&run_dir) {
                    tracing::error!(error = %werr, "could not record the failed agentiflow run");
                }
                AgentiflowError::Io(e)
            };
            if rupu_runtime::managed_work::Context::current()?.is_none() {
                if let Err(error) = rupu_runtime::managed_execution::write_owner(&run_dir, None) {
                    return Err(fail(&mut record, error));
                }
            }

            // ---- envelope and lead ----------------------------------------------------
            let paths = CoveragePaths::new(&workspace, &target_id(&workspace, &id));
            // The lead records findings against the same engagement the envelope
            // evaluates, so hand it its own shared copy before `active` moves.
            let findings_engagement = Arc::new(active.clone());
            let cfg = EnvelopeConfig {
                goals: def.goals.clone(),
                coverage: def.coverage.clone(),
                ceiling_rounds,
                ceiling_wall_clock,
            };
            // The lead's status tools evaluate the same pooled scope the envelope
            // does, so keep a copy of the paths before the envelope takes them.
            let status_paths = paths.clone();
            let enforced = enforced_budget(def.budget.as_ref(), usd_priceable);
            let mut envelope = Envelope::new(
                paths,
                active,
                cfg,
                enforced.clone(),
                OperatorQueue::new(&run_dir),
                rupu_fleet::Bus::open(&run_dir, rupu_fleet::address::OPERATOR).with_caps(caps),
                started,
            );

            // The lead records findings through `findings.report` and assets
            // through `assets.mark`: its rounds are assembled over the
            // engagement (`findings_engagement`, on top of the `[findings]`
            // base), whose ambient grant offers both, recorded as
            // `ambient:engagement` in the lead's `tool_grant`.
            let findings = rupu_coverage::FindingWriteOptions {
                engagement: Some(findings_engagement.clone()),
                ..assembler.context().findings.clone()
            };
            let assembler = Arc::new(assembler.with_findings(findings));

            // Spend: the flow's ledger, which the lead writes and every child
            // it launches is charged to (rollup copies from a unit process,
            // `--usage-root`).
            let lead_usage = run_dir.join("usage.jsonl");
            let usage = Arc::new(LedgerUsageSource::new(lead_usage.clone(), pricing));
            // The round the lead is in, kept current by `RecordingLead` so the
            // lead's `budget.status` can report rounds elapsed.
            let round = Arc::new(AtomicU32::new(0));
            // Where the catalog lives: the roster tools read it, and the
            // launcher loads and vets the workflows it is asked to start from
            // the same place. The pool's workflow ids are resolved ONCE
            // against it, so the roster index and the allowlist agree.
            let project = Some(workspace.join(".rupu"));
            let catalog: Arc<dyn rupu_tools::CatalogPort> = Arc::new(
                rupu_orchestrator::FsCatalog::new(global.clone(), project.clone()),
            );
            let pool_workflows = pool_workflow_ids(&def.pool.workflows, catalog.as_ref());

            // Units: the lead's `dispatch` / `join` start and await pool agents
            // and workflows as process-isolated children through the flow's
            // launcher (one for every round), which also winds them down when
            // the run stops (below). The children run on their own runtime, so
            // they keep going while the lead is between rounds.
            let children_rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => return Err(fail(&mut record, e)),
            };
            let backend: Arc<dyn rupu_launch::ProcessBackend> = match process_backend {
                Some(b) => b,
                None => match std::env::current_exe() {
                    Ok(exe) => Arc::new(rupu_launch::Subprocess::new(exe, global.clone())),
                    Err(e) => return Err(fail(&mut record, e)),
                },
            };
            let launcher = rupu_launch::RunLauncher::new(rupu_launch::LaunchEnv {
                assembler: Arc::clone(&assembler),
                store: Arc::new(rupu_orchestrator::RunStore::new(global.join("runs"))),
                events: None,
                namer: Some(rupu_codename::SharedNamer::open_or_init(
                    run_dir.join("codenames.json"),
                    || rupu_codename::CrewNamer::new(crew.clone()),
                )),
                backend,
                runtime: children_rt.handle().clone(),
                max_concurrent: assembler
                    .context()
                    .config
                    .dispatch
                    .max_concurrent_children
                    .unwrap_or(rupu_launch::DEFAULT_MAX_CONCURRENT_CHILDREN),
                generation: generation.clone(),
                project: project.clone(),
            });
            let lead_launcher: Arc<dyn rupu_tools::Launcher> =
                Arc::new(AcrossRounds {
                    launcher: Arc::clone(&launcher),
                    round: Arc::clone(&round),
                });
            let workflow_generator = generation
                .is_some()
                .then(|| Arc::clone(&launcher) as Arc<dyn rupu_tools::WorkflowGenerator>);
            let flow_pool = rupu_tools::LaunchPool {
                agents: def.pool.agents.clone(),
                workflows: pool_workflows.clone(),
            };

            // The lead's live status: the envelope's own evaluators over the
            // pooled scope, and the very meter, enforced budget, clock and
            // start the envelope runs against, so `budget.status` reports what
            // the next round check will act on.
            let run_status: Arc<dyn rupu_tools::RunStatus> = Arc::new(FlowStatus::new(
                def.goals.clone(),
                def.coverage.clone(),
                status_paths,
                findings_engagement.clone(),
                BudgetProbe::new(
                    def.budget.clone(),
                    enforced,
                    started,
                    usage.clone() as Arc<dyn UsageSource>,
                    round.clone(),
                    now.clone(),
                ),
            ));

            // The lead's ambient index of what it can dispatch: its pool,
            // resolved against the catalog. (Its messages and directives are
            // delivered by the collectors the assembler gives every run in a
            // message space.)
            let collectors = vec![roster_collector(
                def.pool.agents.clone(),
                pool_workflows,
                catalog.clone(),
            )];
            let lead_cfg = LeadConfig {
                assembler,
                agent: lead.agent,
                per_round_max_turns,
                run_id: id.clone(),
                flow_dir: run_dir.clone(),
                codename: Some(lead_codename),
                transcript_path: run_dir.join("lead").join("transcript.jsonl"),
                objective: mission_objective(&def),
                scope: def.scope.clone(),
                goals: def.goals.clone(),
                workspace: rupu_runtime::assembly::WorkspaceBinding {
                    id: workspace_id,
                    path: workspace.clone(),
                },
                // Resolved by the first round, then carried round to round.
                limits: ModelLimits::unknown(),
                launcher: Some(lead_launcher),
                workflow_generator,
                flow_pool: Some(flow_pool),
                message_bus: Some(Arc::clone(&bus)),
                run_status: Some(run_status),
                catalog: Some(catalog),
                collectors,
                messaging_off: def.messaging_off(),
            };
            let driver = match RunAgentLeadDriver::new(lead_cfg, lead.provider) {
                Ok(d) => d,
                Err(e) => return Err(fail(&mut record, e)),
            };

            let events = EventLog::new(&run_dir);
            let mut lead = RecordingLead {
                inner: driver,
                events: &events,
                now: &*now,
                round,
                usage: usage.clone() as Arc<dyn UsageSource>,
                record: record.clone(),
                run_dir: &run_dir,
            };

            events.emit(
                now(),
                "run_started",
                json!({
                    "id": id,
                    "name": def.name,
                    "goals": def.goals.len(),
                    "engagement_profiles": def.engagement_profiles,
                }),
            );
            let outcome = envelope.run(&mut lead, &*usage, &*now);
            // The run is over: stop every child still running so a stop (a
            // goal met, the ceiling, an operator stop) never leaves orphans,
            // and record each `abandoned`.
            children_rt.block_on(rupu_tools::Launcher::finish(
                launcher.as_ref(),
                &rupu_tools::RunIdentity {
                    run_id: id.clone(),
                    ..Default::default()
                },
                rupu_tools::ParentEnd::Stopped,
            ));
            if let Err(e) = bus.leave(&stop_code(&outcome.stop)) {
                tracing::warn!(error = %e, "could not record the lead leaving the flow's message space");
            }
            // Drop the driver here, in the blocking context its runtime ran in, before
            // anything else can return early.
            drop(lead);
            let ended = now();
            let goals = goal_statuses(&outcome);
            // The final spend, read once the units are wound down.
            let spend = Spend::read(&*usage);
            events.emit(
                ended,
                "run_stopped",
                json!({
                    "stop_reason": stop_code(&outcome.stop),
                    "detail": outcome.stop.to_string(),
                    "rounds": outcome.rounds,
                    "goals": goals,
                    "summary": outcome.summary,
                    "spent_usd": spend.usd,
                    "spent_tokens": spend.tokens,
                }),
            );

            spend.stamp(&mut record);
            record.status = "completed".into();
            record.stop_reason = Some(stop_code(&outcome.stop));
            record.rounds = outcome.rounds;
            record.goals = goals;
            record.ended_at = Some(ended);
            record.runner_pid = None;
            if let Err(e) = record.write(&run_dir) {
                // The run genuinely finished: its outcome is returned below and
                // the `run_stopped` event is already on disk. Only this summary
                // record could not be rewritten, so it may still read `running`
                // until the orphan sweep reconciles it — don't turn a completed
                // run into an error.
                tracing::error!(
                    id = %id,
                    stop = %outcome.stop,
                    error = %e,
                    "agentiflow reached a stop but its final record could not be rewritten; \
                     returning the outcome anyway (record may remain `running` on disk)"
                );
            }
            Ok(outcome)
            })
        })
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupu_launch::testing::ScriptedProcesses;
    use rupu_launch::{ProcOutcome, ProcState, ProcessLaunch};
    use rupu_runtime::argv::{RunArgv, WorkflowRef};
    use rupu_tools::ChildKind;

    /// What a scripted unit launch asked for, read off its argv.
    #[derive(Debug)]
    struct Unit {
        kind: ChildKind,
        name: String,
        prompt: Option<String>,
        engagement: Vec<String>,
        participant: String,
        run_dir: PathBuf,
        inputs: Vec<(String, String)>,
        file: Option<PathBuf>,
    }

    fn unit(launch: &ProcessLaunch) -> Unit {
        match &launch.argv {
            RunArgv::Agent(r) => {
                let space = r.message_space.clone().expect("a unit joins its flow");
                Unit {
                    kind: ChildKind::Agent,
                    name: r.agent.clone(),
                    prompt: r.prompt.clone(),
                    engagement: r.engagement_profiles.clone(),
                    participant: space.participant,
                    run_dir: space.dir,
                    inputs: Vec::new(),
                    file: None,
                }
            }
            RunArgv::Workflow(r) => {
                let flow = r.flow.clone().expect("a unit joins its flow");
                let (name, file) = match &r.workflow {
                    WorkflowRef::Name(n) => (n.clone(), None),
                    WorkflowRef::File(f) => (
                        rupu_orchestrator::Workflow::parse_file(f).unwrap().name,
                        Some(f.clone()),
                    ),
                };
                Unit {
                    kind: ChildKind::Workflow,
                    name,
                    prompt: None,
                    engagement: r.engagement_profiles.clone(),
                    participant: flow.participant,
                    run_dir: flow.run_dir,
                    inputs: r.inputs.clone().into_iter().collect(),
                    file,
                }
            }
            other => panic!("not a unit launch: {other:?}"),
        }
    }

    /// A unit's address on the board: its codename's role tail.
    fn addr(agent: &str, n: u32) -> String {
        format!("{}#{n}", rupu_codename::role_word(agent))
    }

    /// The child `handle` the flow's children ledger records.
    fn child_entry(run_dir: &Path, handle: &str) -> rupu_launch::ledger::ChildEntry {
        rupu_launch::ledger::read(run_dir)
            .into_iter()
            .find(|c| c.started.handle == handle)
            .expect("the child is in the ledger")
    }
    use crate::lead::ProviderFactory;
    use crate::verify_fixtures::full_finding;
    use rupu_agent::runner::CapturingMockProvider;
    use rupu_agent::{MockProvider, ScriptedTurn};
    use rupu_coverage::tools::{verify_finding, VerifyError, VerifyInput};
    use rupu_coverage::{
        append_record, read_findings, Attribution, FindingEvidence, FindingProfile, FindingRecord,
        FindingScope, Ledger, Severity, Surface, Verification, VerificationStatus,
    };
    use serial_test::serial;

    fn started() -> DateTime<Utc> {
        "2026-10-05T12:00:00Z".parse().unwrap()
    }

    /// A one-goal definition: "record at least one finding" (any
    /// classification, unverified). Extra top-level YAML is appended.
    fn def_with(extra: &str) -> AgentiflowDef {
        let yaml = format!(
            "name: itest\n\
             lead: lead\n\
             engagement_profiles: [network]\n\
             goals:\n  \
               - id: any-finding\n    \
                 objective: \"Record at least one finding.\"\n    \
                 target: {{ findings: {{}}, count_gte: 1 }}\n\
             scope: {{ authorized: true }}\n\
             pool: {{ agents: [lead] }}\n\
             {extra}"
        );
        AgentiflowDef::parse_str(&yaml).unwrap()
    }

    fn active() -> ActiveSet {
        rupu_coverage::builtin_registry()
            .unwrap()
            .active_set(&["network".to_string()])
            .unwrap()
    }

    /// The lead's rounds on `make`'s providers, as `mock` / `mock-1`.
    fn injected(make: ProviderFactory) -> crate::lead::LeadProvider {
        crate::lead::LeadProvider::Injected {
            provider: "mock".into(),
            model: "mock-1".into(),
            make,
        }
    }

    /// A factory handing out a fresh one-turn `MockProvider` per round.
    fn one_turn_factory() -> ProviderFactory {
        Box::new(|| -> Box<dyn rupu_providers::LlmProvider> {
            Box::new(MockProvider::new(vec![ScriptedTurn::AssistantText {
                text: "Round done.".into(),
                stop: rupu_agent::StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            }]))
        })
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        global: PathBuf,
        workspace: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("global");
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        Fixture {
            _tmp: tmp,
            global,
            workspace,
        }
    }

    fn opts(fx: &Fixture, def: AgentiflowDef, id: &str) -> RunAgentiflowOpts {
        RunAgentiflowOpts {
            def,
            workspace: fx.workspace.clone(),
            global: fx.global.clone(),
            active: active(),
            started: started(),
            // A frozen clock: wall-clock caps never trip in these tests.
            now: Box::new(started),
            assembler: RunAssembler::new(rupu_runtime::assembly::AssemblyContext::minimal(
                fx.global.clone(),
            )),
            workspace_id: "ws_test".into(),
            lead: LeadInputs {
                agent: rupu_agent::AgentSpec::parse(
                    "---\nname: lead\ntools: []\n---\nYou are the lead.\n",
                )
                .unwrap(),
                provider: injected(one_turn_factory()),
            },
            run_id: id.into(),
            process_backend: None,
            generation: None,
            pricing: PricingConfig::default(),
        }
    }

    /// `[pricing.mock."mock-1"]`: prices the test lead's model so a `budget.usd`
    /// cap is enforceable ($1 / Mtok in, $1 / Mtok out).
    fn mock_pricing() -> PricingConfig {
        let mut cfg = PricingConfig::default();
        cfg.models.entry("mock".into()).or_default().insert(
            "mock-1".into(),
            rupu_config::ModelPricing {
                input_per_mtok: 1.0,
                output_per_mtok: 1.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg
    }

    fn run_dir(fx: &Fixture, id: &str) -> PathBuf {
        agentiflow_dir(&fx.global).join(id)
    }

    fn pooled_paths(fx: &Fixture, id: &str) -> CoveragePaths {
        CoveragePaths::new(&fx.workspace, &target_id(&fx.workspace, id))
    }

    fn events(fx: &Fixture, id: &str) -> Vec<Value> {
        std::fs::read_to_string(run_dir(fx, id).join(EVENTS_FILE))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn kinds(evs: &[Value]) -> Vec<&str> {
        evs.iter().map(|e| e["kind"].as_str().unwrap()).collect()
    }

    /// Seed one (Summary-profile) finding into the run's pooled ledger.
    fn seed_finding(fx: &Fixture, id: &str) {
        let rec = FindingRecord {
            id: "fnd_seed".into(),
            file_path: None,
            line_range: None,
            target_ref: None,
            scope: FindingScope::Repo,
            summary: "seeded".into(),
            severity: Severity::High,
            concern_id: None,
            evidence: FindingEvidence {
                code_excerpt: None,
                rationale: "r".into(),
                references: vec![],
            },
            declared_by: Attribution {
                run_id: "run_seed".into(),
                model: "m".into(),
                surface: Surface::Workflow,
                codename: None,
                agent: None,
                provider: None,
            },
            declared_at: Utc::now(),
            profile: FindingProfile::Summary,
            report: None,
            tags: Vec::new(),
        };
        append_record(&pooled_paths(fx, id), Ledger::Findings, &rec).unwrap();
    }

    // ---- AgentiflowRecord ---------------------------------------------------

    fn sample_record() -> AgentiflowRecord {
        AgentiflowRecord {
            id: "af_x".into(),
            name: "itest".into(),
            engagement_profiles: vec!["network".into(), "web".into()],
            trigger: RunTriggerSource::Agentiflow,
            status: "completed".into(),
            stop_reason: Some("goals_met".into()),
            rounds: 3,
            goals: vec![GoalStatus {
                id: "g".into(),
                met: true,
                current: 10,
                target: 10,
            }],
            started_at: started(),
            ended_at: Some(started() + chrono::Duration::minutes(5)),
            codename: None,
            spent_usd: Some(0.0042),
            spent_tokens: 12_345,
            runner_pid: Some(4321),
        }
    }

    #[test]
    fn a_record_written_before_spend_was_recorded_still_parses() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        // Exactly what an older build wrote: no `spent_*` keys at all.
        let mut old = serde_json::to_value(sample_record()).unwrap();
        let obj = old.as_object_mut().unwrap();
        assert!(obj.remove("spent_usd").is_some());
        assert!(obj.remove("spent_tokens").is_some());
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join(RECORD_FILE), serde_json::to_vec(&old).unwrap()).unwrap();

        let rec = AgentiflowRecord::read(&run).unwrap();
        assert_eq!(rec.spent_usd, None);
        assert_eq!(rec.spent_tokens, 0);
        assert_eq!(rec.rounds, 3, "the rest of the record is intact");
    }

    #[test]
    fn a_record_written_before_runner_pid_still_parses() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        // Same shape as the spend fixture above: an older build's record has
        // no `runner_pid` key.
        let mut old = serde_json::to_value(sample_record()).unwrap();
        let obj = old.as_object_mut().unwrap();
        assert!(obj.remove("runner_pid").is_some());
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join(RECORD_FILE), serde_json::to_vec(&old).unwrap()).unwrap();

        let rec = AgentiflowRecord::read(&run).unwrap();
        assert_eq!(rec.runner_pid, None);
        assert_eq!(rec.spent_tokens, 12_345, "the rest of the record is intact");
    }

    #[test]
    fn record_round_trips_through_agentiflow_json() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        let rec = sample_record();
        rec.write(&run).unwrap();
        assert!(run.join(RECORD_FILE).is_file());
        assert_eq!(AgentiflowRecord::read(&run).unwrap(), rec);
        // The trigger is persisted in its snake_case wire form.
        let raw = std::fs::read_to_string(run.join(RECORD_FILE)).unwrap();
        assert!(raw.contains("\"agentiflow\""), "{raw}");
        // ...and so is the spend.
        let json: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["spent_usd"], 0.0042, "{raw}");
        assert_eq!(json["spent_tokens"], 12_345, "{raw}");
    }

    #[test]
    fn record_write_is_atomic_and_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path().join("run");
        let mut rec = sample_record();
        rec.write(&run).unwrap();
        rec.status = "running".into();
        rec.rounds = 9;
        rec.write(&run).unwrap();
        assert_eq!(AgentiflowRecord::read(&run).unwrap().rounds, 9);
        // The temp file was renamed away, not left behind.
        let names: Vec<_> = std::fs::read_dir(&run)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [RECORD_FILE], "{names:?}");
    }

    #[test]
    fn new_run_id_is_a_safe_unique_path_component() {
        let a = new_run_id();
        let b = new_run_id();
        assert_ne!(a, b);
        assert!(a.starts_with("af_"), "{a}");
        assert!(validate_run_id(&a).is_ok());
    }

    #[test]
    fn run_ids_that_could_escape_the_run_dir_are_rejected() {
        for bad in ["", "../x", "a/b", "a\\b", ".", "..", "a b", "x\0y"] {
            assert!(validate_run_id(bad).is_err(), "{bad:?} must be rejected");
        }
        assert!(validate_run_id(&"a".repeat(129)).is_err());
        assert!(validate_run_id("af_01J-test_1").is_ok());
    }

    // ---- terminator predicate ----------------------------------------------

    #[test]
    fn terminator_predicate_counts_only_effective_stops() {
        // `priced`: whether the lead's model has a price (only `budget.usd`
        // cares).
        let t = |def: &AgentiflowDef| has_automatic_terminator(def, true);
        // A required goal terminates.
        assert!(t(&def_with("")));
        // No required goal, nothing else: operator-only.
        let with = operator_only;
        assert!(!t(&with("")));
        assert!(t(&with("round: { ceiling: { rounds: 3 } }")));
        assert!(t(&with("round: { ceiling: { wall_clock: 1h } }")));
        assert!(t(&with("budget: { rounds: 5 }")));
        assert!(t(&with("budget: { wall_clock: 2h }")));
        assert!(t(&with("coverage: { reach: 0.5 }")));
        // An empty ceiling / budget block caps nothing.
        assert!(!t(&with("round: { ceiling: {} }")));
        assert!(!t(&with("budget: {}")));
        // A tokens cap is metered from the ledgers, so it is a terminator
        // whether or not anything is priced.
        assert!(t(&with("budget: { tokens: 1000 }")));
        assert!(has_automatic_terminator(
            &with("budget: { tokens: 1000 }"),
            false
        ));
        // A usd cap is a terminator only when the lead's model is priceable.
        assert!(t(&with("budget: { usd: 5.0 }")));
        assert!(!has_automatic_terminator(
            &with("budget: { usd: 5.0 }"),
            false
        ));
        // ...and an unpriceable usd cap does not hide a real one beside it.
        assert!(has_automatic_terminator(
            &with("budget: { usd: 5.0, rounds: 3 }"),
            false
        ));
    }

    #[test]
    fn an_unpriceable_usd_cap_is_not_passed_to_the_enforcer() {
        let def = operator_only("budget: { usd: 5.0, tokens: 100, rounds: 3 }");
        // Priceable: the budget is enforced as written.
        let b = enforced_budget(def.budget.as_ref(), true);
        assert_eq!(b.usd, Some(5.0));
        assert_eq!((b.tokens, b.rounds), (Some(100), Some(3)));
        // Unpriceable: only the usd dimension is dropped.
        let b = enforced_budget(def.budget.as_ref(), false);
        assert_eq!(b.usd, None);
        assert_eq!((b.tokens, b.rounds), (Some(100), Some(3)));
        // No budget at all: nothing to enforce either way.
        let none = enforced_budget(None, false);
        assert_eq!((none.usd, none.tokens, none.rounds), (None, None, None));
    }

    // ---- run_agentiflow, end to end ----------------------------------------

    #[test]
    fn goals_met_before_round_zero_stops_without_running_the_lead() {
        let fx = fixture();
        let id = "af_goalsmet";
        seed_finding(&fx, id);

        let out = run_agentiflow(opts(&fx, def_with(""), id)).unwrap();
        assert_eq!(out.stop, StopReason::GoalsMet);
        assert_eq!(out.rounds, 0);

        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(rec.id, id);
        assert_eq!(rec.name, "itest");
        assert_eq!(rec.status, "completed");
        assert_eq!(rec.stop_reason.as_deref(), Some("goals_met"));
        assert_eq!(rec.rounds, 0);
        assert_eq!(rec.trigger, RunTriggerSource::Agentiflow);
        assert_eq!(rec.engagement_profiles, ["network"]);
        assert_eq!(rec.started_at, started());
        assert_eq!(rec.ended_at, Some(started()));
        assert_eq!(
            rec.goals,
            [GoalStatus {
                id: "any-finding".into(),
                met: true,
                current: 1,
                target: 1
            }]
        );

        let evs = events(&fx, id);
        assert_eq!(kinds(&evs), ["run_started", "run_stopped"], "{evs:?}");
        assert_eq!(evs[0]["id"], id);
        assert_eq!(evs[1]["stop_reason"], "goals_met");
        assert_eq!(evs[1]["rounds"], 0);
        assert!(evs[0]["ts"]
            .as_str()
            .unwrap()
            .starts_with("2026-10-05T12:00:00"));

        // The lead's directory exists, but it never ran a round.
        let lead = run_dir(&fx, id).join("lead");
        assert!(lead.is_dir());
        assert_eq!(std::fs::read_dir(&lead).unwrap().count(), 0);
    }

    #[test]
    fn a_run_snapshots_its_definition_as_agentiflow_yaml() {
        let fx = fixture();
        let id = "af_snapshot";
        let def = def_with(
            "description: Snapshot me.\n\
             coverage: { reach: 0.5, depth: tested }\n\
             budget: { wall_clock: 2h, rounds: 9, soft_at: 0.8 }\n\
             round: { lead_max_turns: 3, ceiling: { rounds: 1 } }\n\
             trigger: manual\n",
        );
        let expected = serde_yaml::to_string(&def).unwrap();

        run_agentiflow(opts(&fx, def, id)).unwrap();

        let dir = run_dir(&fx, id);
        let snap = std::fs::read_to_string(dir.join("agentiflow.yaml")).unwrap();
        // No half-written temp file is left behind.
        assert!(!dir.join(".agentiflow.yaml.tmp").exists());
        let back = AgentiflowDef::parse_str(&snap).unwrap();
        assert_eq!(back.name, "itest");
        assert_eq!(back.description.as_deref(), Some("Snapshot me."));
        assert_eq!(back.lead, "lead");
        assert_eq!(back.engagement_profiles, ["network"]);
        assert_eq!(back.goals.len(), 1);
        assert_eq!(back.goals[0].id, "any-finding");
        assert_eq!(back.goals[0].target.count_gte, Some(1));
        assert!(back.scope.authorized);
        assert_eq!(back.pool.agents, ["lead"]);
        assert_eq!(back.coverage.as_ref().unwrap().reach, 0.5);
        assert_eq!(
            back.coverage.as_ref().unwrap().depth.as_deref(),
            Some("tested")
        );
        let budget = back.budget.as_ref().unwrap();
        assert_eq!(budget.wall_clock.as_deref(), Some("2h"));
        assert_eq!(budget.rounds, Some(9));
        assert_eq!(back.trigger.as_deref(), Some("manual"));
        // Every field survives: the snapshot re-serializes to the same YAML.
        assert_eq!(serde_yaml::to_string(&back).unwrap(), expected);
        assert_eq!(snap, expected);
    }

    #[test]
    fn a_rejected_run_writes_no_snapshot() {
        let fx = fixture();
        // An id that could escape the run dir is rejected before any disk write.
        let o = opts(&fx, def_with(""), "../escape");
        assert!(run_agentiflow(o).is_err());
        assert!(!agentiflow_dir(&fx.global).exists());
    }

    #[test]
    fn ceiling_runs_the_lead_for_the_capped_rounds() {
        let fx = fixture();
        let id = "af_ceiling";
        let def = def_with("round: { lead_max_turns: 3, ceiling: { rounds: 2 } }");

        let out = run_agentiflow(opts(&fx, def, id)).unwrap();
        assert_eq!(out.stop, StopReason::Ceiling);
        assert_eq!(out.rounds, 2);

        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(rec.status, "completed");
        assert_eq!(rec.stop_reason.as_deref(), Some("ceiling"));
        assert_eq!(rec.rounds, 2);
        assert!(!rec.goals[0].met);

        let evs = events(&fx, id);
        assert_eq!(
            kinds(&evs),
            ["run_started", "round", "round", "run_stopped"],
            "{evs:?}"
        );
        assert_eq!(evs[1]["round"], 0);
        assert_eq!(evs[2]["round"], 1);
        assert_eq!(evs[1]["outcome"], "yielded");
        assert_eq!(evs[1]["budget"], "ok");
        assert_eq!(evs[1]["goals_met"], 0);
        assert_eq!(evs[1]["goals_total"], 1);
        assert_eq!(evs[3]["stop_reason"], "ceiling");
        assert_eq!(evs[3]["rounds"], 2);

        // Each round wrote its own transcript beside the configured base path.
        let lead = run_dir(&fx, id).join("lead");
        assert!(lead.join("transcript.r0.jsonl").is_file());
        assert!(lead.join("transcript.r1.jsonl").is_file());
        assert!(!lead.join("transcript.r2.jsonl").exists());
    }

    #[test]
    fn the_lead_refreshes_its_execution_each_round_and_leaves_at_the_end() {
        let fx = fixture();
        let id = "af_joined";
        let out =
            run_agentiflow(opts(&fx, def_with("round: { ceiling: { rounds: 2 } }"), id)).unwrap();
        assert_eq!(out.rounds, 2);
        let lines: Vec<Value> =
            std::fs::read_to_string(run_dir(&fx, id).join("participants.jsonl"))
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
        let events: Vec<(&str, &str)> = lines
            .iter()
            .map(|l| (l["t"].as_str().unwrap(), l["address"].as_str().unwrap()))
            .collect();
        assert_eq!(
            events,
            [
                ("joined", "lead"),
                ("joined", "lead"),
                ("joined", "lead"),
                ("left", "lead")
            ],
            "{lines:?}"
        );
        assert!(lines[0].get("work_execution_id").is_none());
        let first = lines[1]["work_execution_id"].as_str().unwrap();
        let second = lines[2]["work_execution_id"].as_str().unwrap();
        assert!(first.starts_with("exec_"));
        assert!(second.starts_with("exec_"));
        assert_ne!(
            first, second,
            "each round must have a fresh execution identity"
        );
        assert_eq!(lines[3]["work_execution_id"], second);
        assert_eq!(lines[0]["kind"], "flow_lead");
        assert_eq!(lines[0]["pid"], std::process::id());
    }

    #[test]
    fn an_operator_stop_enqueued_before_the_run_ends_it_at_round_zero() {
        let fx = fixture();
        let id = "af_opstop";
        // The operator queue is rooted at the run dir and exists before the
        // run starts (that is why the caller mints the id).
        OperatorQueue::new(run_dir(&fx, id)).request_stop().unwrap();

        let out = run_agentiflow(opts(&fx, def_with(""), id)).unwrap();
        assert_eq!(out.stop, StopReason::OperatorStop);
        assert_eq!(out.rounds, 0);

        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(rec.status, "completed");
        assert_eq!(rec.stop_reason.as_deref(), Some("operator_stop"));
        let evs = events(&fx, id);
        assert_eq!(kinds(&evs), ["run_started", "run_stopped"], "{evs:?}");
        // The stop was consumed from the queue.
        assert!(OperatorQueue::new(run_dir(&fx, id))
            .drain()
            .unwrap()
            .is_empty());
    }

    /// Run `f` with a thread-local tracing subscriber and return what it
    /// logged. `run_agentiflow` carries the caller's dispatcher to its worker thread.
    ///
    /// Every caller MUST be `#[serial(agentiflow_logs)]`. `with_default` builds a
    /// `Dispatch`, which registers it process-wide and rebuilds `tracing`'s global
    /// callsite-interest cache and max-level gate (`tracing_core::callsite`) by
    /// reducing over the set of live dispatchers. That gate is what every
    /// `tracing::warn!` consults before firing. Two concurrent `capture_logs`
    /// calls therefore race this global state: one test's `with_default` entry can
    /// rewrite the gate while another test's warning is mid-flight, silently
    /// dropping it. Serializing these tests against one another removes the only
    /// source of that concurrency (nothing else in the crate installs a
    /// subscriber), so the global state is quiescent whenever a warning is emitted.
    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let sub = tracing_subscriber::fmt()
            .with_writer({
                let buf = buf.clone();
                move || buf.clone()
            })
            .with_ansi(false)
            .finish();
        let out = tracing::subscriber::with_default(sub, f);
        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        (out, logged)
    }

    /// One optional goal, no coverage / budget / ceiling: only an operator
    /// stop can end it. `extra` is appended (e.g. a `budget:` block).
    fn operator_only(extra: &str) -> AgentiflowDef {
        AgentiflowDef::parse_str(&format!(
            "name: opsonly\nlead: lead\nengagement_profiles: [network]\n\
             goals:\n  - id: g\n    objective: o\n    required: false\n    \
             target: {{ findings: {{}}, count_gte: 1 }}\n\
             scope: {{ authorized: true }}\npool: {{ agents: [lead] }}\n{extra}"
        ))
        .unwrap()
    }

    fn enqueue_stop(fx: &Fixture, id: &str) {
        OperatorQueue::new(run_dir(fx, id)).request_stop().unwrap();
    }

    #[test]
    #[serial(agentiflow_logs)] // installs a tracing subscriber; see `capture_logs`.
    fn a_flow_with_no_automatic_terminator_warns_but_still_runs() {
        let fx = fixture();
        enqueue_stop(&fx, "af_noterm");
        let (out, logs) =
            capture_logs(|| run_agentiflow(opts(&fx, operator_only(""), "af_noterm")));
        // Operator-only is a valid explicit mode: warned about, never rejected.
        assert_eq!(out.unwrap().stop, StopReason::OperatorStop);
        assert!(
            logs.contains("no automatic terminator; it will run until an operator stop"),
            "{logs}"
        );

        // A flow that HAS a terminator does not warn.
        let id = "af_hasterm";
        enqueue_stop(&fx, id);
        let (out, logs) = capture_logs(|| run_agentiflow(opts(&fx, def_with(""), id)));
        out.unwrap();
        assert!(!logs.contains("no automatic terminator"), "{logs}");
    }

    #[test]
    #[serial(agentiflow_logs)] // installs a tracing subscriber; see `capture_logs`.
    fn an_unpriceable_usd_cap_is_warned_about_and_is_not_a_terminator() {
        let fx = fixture();
        let id = "af_usd";
        enqueue_stop(&fx, id);
        // The test lead is `mock` / `mock-1`: nothing prices it.
        let (out, logs) =
            capture_logs(|| run_agentiflow(opts(&fx, operator_only("budget: { usd: 5.0 }"), id)));
        out.unwrap();
        assert!(logs.contains("budget.usd cannot be enforced"), "{logs}");
        assert!(logs.contains("mock-1"), "names the model: {logs}");
        // ...and a usd-only budget it cannot price is not mistaken for a terminator.
        assert!(logs.contains("no automatic terminator"), "{logs}");
    }

    #[test]
    #[serial(agentiflow_logs)] // installs a tracing subscriber; see `capture_logs`.
    fn a_priceable_usd_cap_enforces_and_does_not_warn() {
        let fx = fixture();
        let id = "af_usd_priced";
        enqueue_stop(&fx, id);
        let mut o = opts(&fx, operator_only("budget: { usd: 5.0 }"), id);
        o.pricing = mock_pricing();
        let (out, logs) = capture_logs(|| run_agentiflow(o));
        out.unwrap();
        assert!(!logs.contains("cannot be enforced"), "{logs}");
        // The usd cap IS an automatic terminator now.
        assert!(!logs.contains("no automatic terminator"), "{logs}");
    }

    #[test]
    #[serial(agentiflow_logs)] // installs a tracing subscriber; see `capture_logs`.
    fn a_tokens_cap_enforces_and_does_not_warn() {
        let fx = fixture();
        let id = "af_tokens_warn";
        enqueue_stop(&fx, id);
        // No pricing at all: tokens still enforce, so there is nothing to warn about.
        let (out, logs) = capture_logs(|| {
            run_agentiflow(opts(&fx, operator_only("budget: { tokens: 1000 }"), id))
        });
        out.unwrap();
        assert!(!logs.contains("cannot be enforced"), "{logs}");
        assert!(!logs.contains("not enforced"), "{logs}");
        assert!(!logs.contains("no automatic terminator"), "{logs}");
    }

    /// Each round of the one-turn test lead bills 1 input + 1 output token to
    /// `mock` / `mock-1`, so after N rounds the ledger holds 2N billable
    /// tokens and (at $1 / Mtok both ways) N * 2e-6 USD.
    #[test]
    fn a_tokens_cap_stops_the_run_from_the_leads_own_ledger() {
        let fx = fixture();
        let id = "af_tokens_stop";
        // Round 0: 0 spent. Round 1: 2. Round 2: 4 >= 4 -> Hard.
        let out = run_agentiflow(opts(&fx, operator_only("budget: { tokens: 4 }"), id)).unwrap();
        assert_eq!(
            out.stop,
            StopReason::BudgetExhausted {
                dimension: "tokens".into()
            }
        );
        assert_eq!(out.rounds, 2, "two rounds ran before the cap tripped");

        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(rec.stop_reason.as_deref(), Some("budget_exhausted:tokens"));
        // The lead's spend landed in `<run dir>/usage.jsonl`, not a RunStore dir.
        let ledger = run_dir(&fx, id).join("usage.jsonl");
        let totals = crate::usage::fold_tokens(&[ledger]);
        assert_eq!(totals.total.billable(), 4);
    }

    #[test]
    fn a_usd_cap_on_a_priced_lead_stops_the_run() {
        let fx = fixture();
        let id = "af_usd_stop";
        // 1e-6 USD cap = the first round's spend (1 in + 1 out at $1/Mtok = 2e-6).
        let mut o = opts(&fx, operator_only("budget: { usd: 0.000001 }"), id);
        o.pricing = mock_pricing();
        let out = run_agentiflow(o).unwrap();
        assert_eq!(
            out.stop,
            StopReason::BudgetExhausted {
                dimension: "usd".into()
            }
        );
        assert_eq!(out.rounds, 1, "round 0 ran, then its spend tripped the cap");
    }

    // ---- persisted spend ------------------------------------------------------

    /// [`one_turn_factory`], also noting what the ON-DISK record says each time
    /// a round builds its provider. The provider is built as a round starts,
    /// so the record it sees is the one the previous round left.
    fn spend_watching_factory(
        run_dir: PathBuf,
        seen: Arc<std::sync::Mutex<Vec<AgentiflowRecord>>>,
    ) -> ProviderFactory {
        let mut inner = one_turn_factory();
        Box::new(move || {
            seen.lock()
                .unwrap()
                .push(AgentiflowRecord::read(&run_dir).unwrap());
            inner()
        })
    }

    fn close(got: f64, want: f64) -> bool {
        (got - want).abs() < 1e-12
    }

    /// Each round of the one-turn test lead bills 1 in + 1 out at $1 / Mtok:
    /// 2 tokens and 2e-6 USD per round, cumulative.
    #[test]
    fn spend_is_recorded_per_round_in_the_events_and_on_the_running_record() {
        let fx = fixture();
        let id = "af_spend";
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let def = operator_only("round: { ceiling: { rounds: 3 } }");
        let mut o = opts(&fx, def, id);
        o.pricing = mock_pricing();
        o.lead.provider = injected(spend_watching_factory(run_dir(&fx, id), seen.clone()));
        let out = run_agentiflow(o).unwrap();
        assert_eq!(out.rounds, 3);

        // The `round` events carry the cumulative spend as each round ended...
        let evs = events(&fx, id);
        let rounds: Vec<&Value> = evs.iter().filter(|e| e["kind"] == "round").collect();
        assert_eq!(rounds.len(), 3, "{evs:?}");
        for (i, r) in rounds.iter().enumerate() {
            let n = (i as u64 + 1) * 2;
            assert_eq!(r["spent_tokens"], n, "round {i}: {r}");
            assert!(
                close(r["spent_usd"].as_f64().unwrap(), n as f64 * 1e-6),
                "round {i}: {r}"
            );
        }
        // ...and `run_stopped` carries the totals.
        let stopped = evs.last().unwrap();
        assert_eq!(stopped["kind"], "run_stopped");
        assert_eq!(stopped["spent_tokens"], 6, "{stopped}");
        assert!(close(stopped["spent_usd"].as_f64().unwrap(), 6e-6));

        // Live: while the run was going, each round found the record `running`
        // with the spend the previous round had left (none metered before round 0).
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|r| r.status == "running"));
        assert_eq!((seen[0].spent_usd, seen[0].spent_tokens), (None, 0));
        assert_eq!(seen[1].spent_tokens, 2);
        assert!(close(seen[1].spent_usd.unwrap(), 2e-6));
        assert_eq!(seen[2].spent_tokens, 4);
        assert!(close(seen[2].spent_usd.unwrap(), 4e-6));

        // The final record is the totals.
        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(rec.status, "completed");
        assert_eq!(rec.spent_tokens, 6);
        assert!(close(rec.spent_usd.unwrap(), 6e-6));
    }

    /// The reaper and `agentiflow stop` signal `runner_pid`, so a `running`
    /// record must name the process actually executing the run (this one, here),
    /// and a finished record must not keep naming a pid that may be recycled.
    #[test]
    fn running_record_stamps_this_processes_pid_and_the_final_one_clears_it() {
        let fx = fixture();
        let id = "af_runner_pid";
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let def = operator_only("round: { ceiling: { rounds: 2 } }");
        let mut o = opts(&fx, def, id);
        o.lead.provider = injected(spend_watching_factory(run_dir(&fx, id), seen.clone()));
        run_agentiflow(o).unwrap();

        // Every in-flight read (each round, after the per-round rewrite too)
        // found the record running and owned by this process.
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|r| r.status == "running"));
        assert!(
            seen.iter()
                .all(|r| r.runner_pid == Some(std::process::id())),
            "{seen:?}"
        );

        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(rec.status, "completed");
        assert_eq!(rec.runner_pid, None);
    }

    #[test]
    fn a_run_that_never_ran_the_lead_records_zero_spend_not_none() {
        let fx = fixture();
        let id = "af_spend_zero";
        seed_finding(&fx, id);
        run_agentiflow(opts(&fx, def_with(""), id)).unwrap();

        // Metered, and nothing was spent: `Some(0)`, so a reader can tell it
        // from a record that predates metering.
        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!((rec.spent_usd, rec.spent_tokens), (Some(0.0), 0));
        let stopped = events(&fx, id).pop().unwrap();
        assert_eq!(stopped["spent_tokens"], 0, "{stopped}");
        assert_eq!(stopped["spent_usd"], 0.0, "{stopped}");
    }

    #[test]
    fn an_unpriced_model_still_records_its_tokens_and_zero_usd() {
        let fx = fixture();
        let id = "af_spend_unpriced";
        // No `[pricing]` for `mock` / `mock-1`: tokens count, usd reads $0.
        let def = operator_only("round: { ceiling: { rounds: 2 } }");
        run_agentiflow(opts(&fx, def, id)).unwrap();
        let rec = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(rec.spent_tokens, 4);
        assert_eq!(rec.spent_usd, Some(0.0));
    }

    #[test]
    fn a_usd_cap_the_lead_cannot_price_never_stops_the_run() {
        let fx = fixture();
        let id = "af_usd_unpriced";
        // No price for `mock` / `mock-1`: the cap is dropped, so only the
        // ceiling ends the run (an enforced-as-$0 cap would also never trip,
        // but a ZERO cap would have hard-stopped at round 0 if it were passed in).
        let def = operator_only("budget: { usd: 0.0 }\nround: { ceiling: { rounds: 2 } }");
        let out = run_agentiflow(opts(&fx, def, id)).unwrap();
        assert_eq!(out.stop, StopReason::Ceiling);
        assert_eq!(out.rounds, 2);
    }

    /// The latest `budget.status` result in a request (the last text that is
    /// a JSON object carrying a `stage`, or the `no budget set` reply).
    fn latest_budget_report(req: &rupu_providers::LlmRequest) -> Value {
        request_texts(req)
            .iter()
            .rev()
            .filter_map(|t| serde_json::from_str::<Value>(t).ok())
            .find(|v| v.get("stage").is_some() || v.get("budget").is_some())
            .expect("a budget.status result reached the lead")
    }

    /// R6: a flow is named at its start — the record carries its crew and
    /// the lead runs as `<crew>/<role>` — and the lead's rounds record the
    /// workspace's real id (the launch site's `WorkspaceStore::upsert`), not
    /// a synthetic one.
    #[test]
    fn the_flow_and_its_lead_are_named_and_the_lead_runs_in_the_real_workspace() {
        let fx = fixture();
        let id = "af_named";
        let o = opts(&fx, operator_only("round: { ceiling: { rounds: 1 } }"), id);
        run_agentiflow(o).unwrap();

        let crew = rupu_codename::crew_for(id);
        let record = AgentiflowRecord::read(&run_dir(&fx, id)).unwrap();
        assert_eq!(record.codename.as_deref(), Some(crew.as_str()));

        let start: Value =
            std::fs::read_to_string(run_dir(&fx, id).join("lead").join("transcript.r0.jsonl"))
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .find(|v| v["type"] == "run_start")
                .expect("the round's run_start");
        assert_eq!(
            start["data"]["codename"],
            format!("{crew}/{}", rupu_codename::role_word("lead"))
        );
        assert_eq!(start["data"]["workspace_id"], "ws_test");
    }

    #[test]
    fn the_lead_reads_its_budget_through_budget_status_round_by_round() {
        let fx = fixture();
        let id = "af_budget_status";
        // Two rounds, each: ask for the budget, then finish. Every scripted
        // turn (the tool turn and the closing turn alike) bills 1 in + 1 out.
        let (factory, captured) = capturing_factory(vec![
            vec![tool_turn("t0", "budget.status", json!({})), done_turn()],
            vec![tool_turn("t1", "budget.status", json!({})), done_turn()],
        ]);
        let mut o = opts(
            &fx,
            operator_only("budget: { tokens: 1000, rounds: 5 }\nround: { ceiling: { rounds: 2 } }"),
            id,
        );
        o.lead.provider = injected(factory);
        let out = run_agentiflow(o).unwrap();
        assert_eq!(out.stop, StopReason::Ceiling, "{:?}", out.stop);
        assert_eq!(out.rounds, 2);

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 4, "two model calls per round");

        // Round 0: only the tool-calling turn (1 in + 1 out) has been billed,
        // no round has completed, and both caps are far off.
        let r0 = latest_budget_report(&reqs[1]);
        assert_eq!(r0["stage"], "ok", "{r0}");
        assert_eq!(r0["tokens"]["cap"], 1000);
        assert_eq!(r0["tokens"]["spent"], 2);
        assert_eq!(r0["rounds"]["cap"], 5);
        assert_eq!(r0["rounds"]["elapsed"], 0);
        // Only the dimensions the flow sets.
        assert!(
            r0.get("usd").is_none() && r0.get("wall_clock").is_none(),
            "{r0}"
        );

        // Round 1: round 0's two turns and this round's tool turn (2 tokens
        // each) are spent, read live from the lead's ledger, and one round has
        // elapsed.
        let r1 = latest_budget_report(&reqs[3]);
        assert_eq!(r1["tokens"]["spent"], 6, "{r1}");
        assert_eq!(r1["tokens"]["remaining"], 994);
        assert_eq!(r1["rounds"]["elapsed"], 1);
        assert_eq!(r1["rounds"]["remaining"], 4);
    }

    #[test]
    fn budget_status_reports_a_usd_cap_the_lead_cannot_price_as_not_enforced() {
        let fx = fixture();
        let id = "af_budget_status_unpriced";
        let (factory, captured) = capturing_factory(vec![vec![
            tool_turn("t0", "budget.status", json!({})),
            done_turn(),
        ]]);
        // No price for `mock` / `mock-1`: the envelope drops the usd cap.
        let mut o = opts(
            &fx,
            operator_only("budget: { usd: 5.0, tokens: 1000 }\nround: { ceiling: { rounds: 1 } }"),
            id,
        );
        o.lead.provider = injected(factory);
        run_agentiflow(o).unwrap();
        let reqs = captured.lock().unwrap().clone();
        let r = latest_budget_report(&reqs[1]);
        assert_eq!(r["usd"]["enforced"], false, "{r}");
        assert_eq!(r["usd"]["cap"], 5.0);
        assert_eq!(r["tokens"]["state"], "ok");
    }

    #[test]
    fn budget_status_says_so_when_the_flow_sets_no_budget() {
        let fx = fixture();
        let id = "af_budget_status_none";
        let (factory, captured) = capturing_factory(vec![vec![
            tool_turn("t0", "budget.status", json!({})),
            done_turn(),
        ]]);
        let mut o = opts(&fx, operator_only("round: { ceiling: { rounds: 1 } }"), id);
        o.lead.provider = injected(factory);
        run_agentiflow(o).unwrap();
        let reqs = captured.lock().unwrap().clone();
        let r = latest_budget_report(&reqs[1]);
        assert_eq!(r, json!({ "budget": null, "detail": "no budget set" }));
    }

    #[test]
    fn evidence_pools_under_the_run_ids_scope() {
        // A finding seeded under ANOTHER run's scope must not satisfy this
        // run's goal: the pooled target is keyed by the agentiflow id.
        let fx = fixture();
        seed_finding(&fx, "af_other");
        let def = def_with("round: { ceiling: { rounds: 1 } }");
        let out = run_agentiflow(opts(&fx, def, "af_mine")).unwrap();
        assert_eq!(out.stop, StopReason::Ceiling);
        assert_ne!(
            pooled_paths(&fx, "af_mine").root,
            pooled_paths(&fx, "af_other").root
        );
    }

    /// A synthetic, complete full-profile report: the same fixture
    /// `rupu-coverage`'s own report tests validate.
    fn sample_report() -> Value {
        serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../rupu-coverage/tests/fixtures/finding_report/valid_full.json"
        )))
        .unwrap()
    }

    /// A factory whose every round makes one `report_finding` call (a
    /// complete report plus the `network:service` asset the active profile
    /// requires), then stops.
    fn report_finding_factory() -> ProviderFactory {
        Box::new(|| -> Box<dyn rupu_providers::LlmProvider> {
            Box::new(MockProvider::new(vec![
                ScriptedTurn::AssistantToolUse {
                    text: None,
                    tool_id: "t1".into(),
                    tool_name: "report_finding".into(),
                    tool_input: json!({
                        "scope": "repo",
                        "report": sample_report(),
                        "asset": {
                            "kind": "network:service",
                            "coordinates": [
                                { "t": "host", "v": "10.0.0.5" },
                                { "t": "port", "v": { "number": 22, "proto": "tcp" } }
                            ]
                        }
                    }),
                    stop: rupu_agent::StopReason::ToolUse,
                },
                ScriptedTurn::AssistantText {
                    text: "Round done.".into(),
                    stop: rupu_agent::StopReason::EndTurn,
                    input_tokens: 1,
                    output_tokens: 1,
                },
            ]))
        })
    }

    #[test]
    fn a_lead_finding_lands_in_the_pooled_scope() {
        // The goal evaluator reads `target_id(workspace, run id)`; the lead's
        // `report_finding` must write there, not under `target_id(workspace,
        // <lead agent name>)`, or no finding-goal could ever be met.
        let fx = fixture();
        let id = "af_finding";
        let mut o = opts(&fx, def_with("round: { ceiling: { rounds: 1 } }"), id);
        o.lead.provider = injected(report_finding_factory());
        let out = run_agentiflow(o).unwrap();

        let findings = std::fs::read_to_string(&pooled_paths(&fx, id).findings).unwrap_or_default();
        assert!(
            !findings.trim().is_empty(),
            "the lead's finding is in the pooled scope ledger"
        );
        // ...and the lead's own default scope stayed empty.
        let stray = CoveragePaths::new(&fx.workspace, &target_id(&fx.workspace, "lead"));
        assert!(
            std::fs::read_to_string(&stray.findings)
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "nothing leaked into the lead's own scope"
        );
        // The evaluator saw it: the finding goal is met from the pooled ledger.
        assert_eq!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);
    }

    /// Every request a [`CapturingMockProvider`] saw, shared across the
    /// providers the factory mints (one per round).
    type Captured = Arc<std::sync::Mutex<Vec<rupu_providers::LlmRequest>>>;

    /// A factory handing out one `CapturingMockProvider` per round -- `rounds[i]`
    /// is round i's script -- all recording into the returned [`Captured`].
    fn capturing_factory(rounds: Vec<Vec<ScriptedTurn>>) -> (ProviderFactory, Captured) {
        let captured: Captured = Arc::default();
        let shared = captured.clone();
        let mut rounds = rounds.into_iter();
        let factory: ProviderFactory = Box::new(move || -> Box<dyn rupu_providers::LlmProvider> {
            let mut p = CapturingMockProvider::new(rounds.next().unwrap_or_default());
            p.captured = shared.clone();
            Box::new(p)
        });
        (factory, captured)
    }

    /// The model-visible text of a request: every text block and tool result.
    /// (`ToolUse` inputs are deliberately left out so a body the lead merely
    /// SENT is not mistaken for one that was delivered back to it.)
    fn request_texts(req: &rupu_providers::LlmRequest) -> Vec<String> {
        use rupu_providers::types::ContentBlock;
        req.messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    fn any_contains(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|t| t.contains(needle))
    }

    fn tool_turn(id: &str, name: &str, input: Value) -> ScriptedTurn {
        ScriptedTurn::AssistantToolUse {
            text: None,
            tool_id: id.into(),
            tool_name: name.into(),
            tool_input: input,
            stop: rupu_agent::StopReason::ToolUse,
        }
    }

    fn done_turn() -> ScriptedTurn {
        ScriptedTurn::AssistantText {
            text: "Round done.".into(),
            stop: rupu_agent::StopReason::EndTurn,
            input_tokens: 1,
            output_tokens: 1,
        }
    }

    #[test]
    fn the_lead_posts_to_the_board_and_sees_a_standing_directive() {
        // The lead lists NO tools of its own (`agent_tools` is empty), so
        // `board.post` can only reach it as an always-on injected tool.
        let fx = fixture();
        let id = "af_board";
        // An operator directive queued on the run's board BEFORE the run starts.
        // This creates `board/` but not `agentiflow.json`, so the run is not
        // refused as already existing, and the run never wipes the directory.
        let seeded = rupu_fleet::Board::new(run_dir(&fx, id));
        seeded
            .put_directive(&rupu_fleet::Directive {
                id: String::new(),
                author: "operator".into(),
                ts: "2026-10-05T11:59:00Z".into(),
                body: "never scan outside 10.0.0.0/24".into(),
                addressed_to: None,
            })
            .unwrap();

        let (factory, captured) = capturing_factory(vec![vec![
            tool_turn(
                "t1",
                "board.post",
                json!({ "kind": "note", "body": "starting on the web tier" }),
            ),
            done_turn(),
        ]]);
        let mut o = opts(&fx, def_with("round: { ceiling: { rounds: 1 } }"), id);
        o.lead.provider = injected(factory);
        let out = run_agentiflow(o).unwrap();
        assert_eq!(out.stop, StopReason::Ceiling, "{:?}", out.stop);

        // (a) The post is in the run's board, read back through a FRESH handle.
        let fresh = rupu_fleet::Board::new(run_dir(&fx, id));
        let posts = fresh.read_posts().unwrap();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0].author, "lead");
        assert_eq!(posts[0].body, "starting on the web tier");
        // The directive survived the run untouched.
        assert_eq!(fresh.read_directives().unwrap().len(), 1);
        // The spec layout: files live at `<run dir>/board/…`, not a doubled subdir.
        assert!(run_dir(&fx, id).join("board/posts.jsonl").is_file());
        assert!(run_dir(&fx, id).join("board/directives.jsonl").is_file());
        assert!(!run_dir(&fx, id).join("board/board").exists());

        // (b) The DirectiveCollector put the standing directive in front of the
        // model on its very first call. Injections are not transcript events, so
        // the request the provider received is where delivery is observable.
        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2, "one model call per scripted turn");
        let first = request_texts(&reqs[0]);
        assert!(
            any_contains(&first, "never scan outside 10.0.0.0/24")
                && any_contains(&first, "source: directive:board"),
            "the directive reaches the lead's first turn: {first:?}"
        );
        // ...and stands: it is re-asserted on the next turn too.
        assert!(any_contains(
            &request_texts(&reqs[1]),
            "never scan outside 10.0.0.0/24"
        ));
        // (c) The tool ran for real: its success result came back to the model.
        assert!(
            any_contains(&request_texts(&reqs[1]), "\"posted\":\"note\""),
            "{:?}",
            request_texts(&reqs[1])
        );
    }

    #[test]
    fn the_lead_receives_mailbox_messages_and_can_send() {
        let fx = fixture();
        let id = "af_mail";
        // A worker's message already waiting in the lead's inbox.
        let seeded = rupu_fleet::Mailbox::new(run_dir(&fx, id));
        seeded
            .send(
                "lead",
                &rupu_fleet::FleetMessage {
                    reply_to: None,
                    reply_recipient: None,
                    from: "worker-1".into(),
                    ts: "2026-10-05T11:59:00Z".into(),
                    body: "port 22 open on 10.0.0.5".into(),
                    ..Default::default()
                },
                64,
            )
            .unwrap();

        // The lead then messages its own inbox via the injected `msg.send`.
        let (factory, captured) = capturing_factory(vec![vec![
            tool_turn(
                "t1",
                "msg.send",
                json!({ "to": "lead", "body": "note-to-self: check ssh next" }),
            ),
            done_turn(),
        ]]);
        let mut o = opts(&fx, def_with("round: { ceiling: { rounds: 1 } }"), id);
        o.lead.provider = injected(factory);
        let out = run_agentiflow(o).unwrap();
        assert_eq!(out.stop, StopReason::Ceiling, "{:?}", out.stop);

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2, "one model call per scripted turn");
        let first = request_texts(&reqs[0]);
        let second = request_texts(&reqs[1]);
        // The worker's message was drained into the first turn...
        assert!(
            any_contains(&first, "port 22 open on 10.0.0.5")
                && any_contains(&first, "source: mailbox:lead"),
            "{first:?}"
        );
        assert!(
            !any_contains(&first, "note-to-self"),
            "not sent yet on turn 0"
        );
        // ...and the lead's own message came back on the turn after it sent it.
        assert!(
            any_contains(&second, "note-to-self: check ssh next"),
            "{second:?}"
        );
        // `Once` delivery: the worker's message persisted in history (not
        // re-drained), so it is still there exactly once.
        let delivered = second
            .iter()
            .filter(|t| t.contains("port 22 open on 10.0.0.5"))
            .count();
        assert_eq!(delivered, 1, "{second:?}");
        // The spec layout: inboxes live at `<run dir>/mailboxes/<participant>/`.
        assert!(run_dir(&fx, id).join("mailboxes").is_dir());
        assert!(!run_dir(&fx, id).join("mailboxes/mailboxes").exists());
        // Both inboxes are now empty.
        let fresh = rupu_fleet::Mailbox::new(run_dir(&fx, id));
        assert!(fresh.drain("lead").unwrap().is_empty());
    }

    // ---- dispatch / join over the fleet supervisor -------------------------

    /// A definition whose pool holds the lead and one worker, `recon`.
    fn def_with_recon_pool(extra: &str) -> AgentiflowDef {
        AgentiflowDef::parse_str(&format!(
            "name: itest\n\
             lead: lead\n\
             engagement_profiles: [network]\n\
             goals:\n  \
               - id: any-finding\n    \
                 objective: \"Record at least one finding.\"\n    \
                 target: {{ findings: {{}}, count_gte: 1 }}\n\
             scope: {{ authorized: true }}\n\
             pool: {{ agents: [lead, recon] }}\n\
             {extra}"
        ))
        .unwrap()
    }

    /// A lead scripted to: try an out-of-pool dispatch, dispatch `recon`, then
    /// `join` on the handle that dispatch returned, then stop. The handle is a
    /// fresh run id, so (unlike a static [`ScriptedTurn`]) the third turn is
    /// built from the tool result the lead actually received.
    struct DispatchingLead {
        calls: usize,
        captured: Captured,
        base: MockProvider,
    }

    impl DispatchingLead {
        fn new(captured: Captured) -> Self {
            Self {
                calls: 0,
                captured,
                base: MockProvider::new(vec![]),
            }
        }

        /// The handle in the latest `dispatch` result the request carries.
        fn handle_in(req: &rupu_providers::LlmRequest) -> String {
            request_texts(req)
                .iter()
                .rev()
                .find_map(|t| {
                    serde_json::from_str::<Value>(t)
                        .ok()
                        .and_then(|v| v["handle"].as_str().map(str::to_string))
                })
                .expect("a dispatch result with a handle reached the lead")
        }

        fn next(&mut self, req: &rupu_providers::LlmRequest) -> MockProvider {
            self.captured.lock().unwrap().push(req.clone());
            let turn = match self.calls {
                0 => tool_turn(
                    "t0",
                    "dispatch",
                    json!({ "agent": "not-in-pool", "prompt": "scan" }),
                ),
                1 => tool_turn(
                    "t1",
                    "dispatch",
                    json!({ "agent": "recon", "prompt": "scan" }),
                ),
                2 => tool_turn(
                    "t2",
                    "join",
                    json!({ "handle": Self::handle_in(req), "timeout_secs": 30 }),
                ),
                _ => done_turn(),
            };
            self.calls += 1;
            MockProvider::new(vec![turn])
        }
    }

    #[async_trait::async_trait]
    impl rupu_providers::LlmProvider for DispatchingLead {
        async fn send(
            &mut self,
            req: &rupu_providers::LlmRequest,
        ) -> Result<rupu_providers::LlmResponse, rupu_providers::ProviderError> {
            self.next(req).send(req).await
        }

        async fn stream(
            &mut self,
            req: &rupu_providers::LlmRequest,
            on_event: &mut (dyn FnMut(rupu_providers::StreamEvent) + Send),
        ) -> Result<rupu_providers::LlmResponse, rupu_providers::ProviderError> {
            self.next(req).stream(req, on_event).await
        }

        fn default_model(&self) -> &str {
            self.base.default_model()
        }

        fn provider_id(&self) -> rupu_providers::ProviderId {
            self.base.provider_id()
        }
    }

    fn a_unit_finding(id: &str) -> FindingRecord {
        FindingRecord {
            id: id.into(),
            file_path: None,
            line_range: None,
            target_ref: None,
            scope: FindingScope::Repo,
            summary: "reported by a unit".into(),
            severity: Severity::High,
            concern_id: None,
            evidence: FindingEvidence {
                code_excerpt: None,
                rationale: "r".into(),
                references: vec![],
            },
            declared_by: Attribution {
                run_id: "run_unit".into(),
                model: "m".into(),
                surface: Surface::Workflow,
                codename: None,
                agent: Some("recon".into()),
                provider: None,
            },
            declared_at: Utc::now(),
            profile: FindingProfile::Summary,
            report: None,
            tags: Vec::new(),
        }
    }

    #[test]
    fn the_lead_dispatches_a_pool_agent_joins_it_and_the_pooled_ledger_has_its_finding() {
        let fx = fixture();
        let id = "af_dispatch";

        // The mock unit does what a real one would, at spawn: it reports a
        // finding into the run's POOLED scope and posts to the run's board.
        let ws = fx.workspace.clone();
        let launcher = Arc::new(
            ScriptedProcesses::scripted(vec![
                ProcState::Running,
                ProcState::Done(ProcOutcome {
                    output: "recon found one issue".into(),
                    success: true,
                }),
            ])
            .with_on_spawn(move |launch| {
                let spec = unit(launch);
                let run_dir = spec.run_dir.clone();
                let paths = CoveragePaths::new(&ws, &target_id(&ws, id));
                append_record(&paths, Ledger::Findings, &a_unit_finding("fnd_unit")).unwrap();
                rupu_fleet::Board::new(run_dir.to_path_buf())
                    .post(&rupu_fleet::BoardPost {
                        id: None,
                        author: spec.participant.clone(),
                        ts: "2026-10-05T12:00:01Z".into(),
                        kind: rupu_fleet::PostKind::Observation,
                        body: "recon is on it".into(),
                        addressed_to: None,
                    })
                    .unwrap();
            }),
        );

        let captured: Captured = Arc::default();
        let shared = captured.clone();
        let mut o = opts(
            &fx,
            def_with_recon_pool("round: { ceiling: { rounds: 1 } }"),
            id,
        );
        o.lead.provider = injected(Box::new(move || -> Box<dyn rupu_providers::LlmProvider> {
            Box::new(DispatchingLead::new(shared.clone()))
        }));
        o.process_backend = Some(launcher.clone());
        let out = run_agentiflow(o).unwrap();

        // The unit's finding satisfied the flow's goal, via the pooled scope.
        assert_eq!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);
        let findings = std::fs::read_to_string(&pooled_paths(&fx, id).findings).unwrap();
        assert!(findings.contains("fnd_unit"), "{findings}");

        // Exactly one unit started: the pool agent, with the def's engagement and
        // a minted unit participant. The out-of-pool request spawned nothing.
        let spawned: Vec<Unit> = launcher.spawned().iter().map(unit).collect();
        assert_eq!(spawned.len(), 1, "{spawned:?}");
        assert_eq!(spawned[0].name, "recon");
        assert_eq!(spawned[0].prompt.as_deref(), Some("scan"));
        assert_eq!(spawned[0].engagement, ["network"]);
        assert_eq!(spawned[0].participant, addr("recon", 1));

        // The lead saw what each tool call returned.
        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 4, "one model call per scripted turn");
        // (a) fail-closed: the out-of-pool dispatch came back as an error.
        let after_refusal = request_texts(&reqs[1]);
        assert!(
            any_contains(&after_refusal, "not in this flow's pool"),
            "{after_refusal:?}"
        );
        // (b) the real dispatch returned a handle...
        let handle = DispatchingLead::handle_in(&reqs[2]);
        assert!(handle.starts_with("ch_"), "{handle}");
        // (c) ...and join returned the unit's outcome for it.
        let after_join = request_texts(&reqs[3]);
        assert!(
            any_contains(&after_join, "recon found one issue")
                && any_contains(&after_join, "\"status\":\"done\""),
            "{after_join:?}"
        );

        // The launcher recorded the unit under its handle, as done.
        let unit = child_entry(&run_dir(&fx, id), &handle);
        assert_eq!(unit.started.name, "recon");
        assert_eq!(unit.started.address, Some(addr("recon", 1)));
        assert_eq!(unit.state(), rupu_tools::ChildState::Done);

        // The unit's board post is on the run's board.
        let posts = rupu_fleet::Board::new(run_dir(&fx, id))
            .read_posts()
            .unwrap();
        assert!(
            posts
                .iter()
                .any(|p| p.author == addr("recon", 1) && p.body == "recon is on it"),
            "{posts:?}"
        );
        // A unit that finished by itself is not signalled at wind-down.
        assert!(launcher.terminated().is_empty());
    }

    // ---- run_workflow over the fleet supervisor ----------------------------

    /// Chooses a lead turn from the turn index and the request it answers.
    type PickTurn = Arc<dyn Fn(usize, &rupu_providers::LlmRequest) -> ScriptedTurn + Send + Sync>;

    /// A lead whose every turn is chosen by `pick(turn index, request)`: for a
    /// script that depends on what an earlier tool call returned (a handle).
    struct PickingLead {
        calls: usize,
        captured: Captured,
        pick: PickTurn,
        base: MockProvider,
    }

    impl PickingLead {
        fn factory(
            captured: Captured,
            pick: impl Fn(usize, &rupu_providers::LlmRequest) -> ScriptedTurn + Send + Sync + 'static,
        ) -> ProviderFactory {
            let pick = Arc::new(pick);
            Box::new(move || -> Box<dyn rupu_providers::LlmProvider> {
                Box::new(PickingLead {
                    calls: 0,
                    captured: captured.clone(),
                    pick: pick.clone(),
                    base: MockProvider::new(vec![]),
                })
            })
        }

        fn next(&mut self, req: &rupu_providers::LlmRequest) -> MockProvider {
            self.captured.lock().unwrap().push(req.clone());
            let turn = (self.pick)(self.calls, req);
            self.calls += 1;
            MockProvider::new(vec![turn])
        }
    }

    #[async_trait::async_trait]
    impl rupu_providers::LlmProvider for PickingLead {
        async fn send(
            &mut self,
            req: &rupu_providers::LlmRequest,
        ) -> Result<rupu_providers::LlmResponse, rupu_providers::ProviderError> {
            self.next(req).send(req).await
        }

        async fn stream(
            &mut self,
            req: &rupu_providers::LlmRequest,
            on_event: &mut (dyn FnMut(rupu_providers::StreamEvent) + Send),
        ) -> Result<rupu_providers::LlmResponse, rupu_providers::ProviderError> {
            self.next(req).stream(req, on_event).await
        }

        fn default_model(&self) -> &str {
            self.base.default_model()
        }

        fn provider_id(&self) -> rupu_providers::ProviderId {
            self.base.provider_id()
        }
    }

    /// A definition whose pool holds the lead and `recon`, plus exactly the
    /// listed pool workflows.
    fn def_with_workflow_pool(workflows: &[&str]) -> AgentiflowDef {
        AgentiflowDef::parse_str(&format!(
            "name: itest\n\
             lead: lead\n\
             engagement_profiles: [network]\n\
             goals:\n  \
               - id: any-finding\n    \
                 objective: \"Record at least one finding.\"\n    \
                 target: {{ findings: {{}}, count_gte: 1 }}\n\
             scope: {{ authorized: true }}\n\
             pool: {{ agents: [lead, recon], workflows: [{}] }}\n\
             round: {{ ceiling: {{ rounds: 1 }} }}\n",
            workflows.join(", ")
        ))
        .unwrap()
    }

    /// Write a workflow file under the fixture workspace's `.rupu/workflows/`.
    fn write_workflow(fx: &Fixture, id: &str, yaml: &str) {
        let dir = fx.workspace.join(".rupu").join("workflows");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.yaml")), yaml).unwrap();
    }

    #[test]
    fn the_lead_runs_a_pool_workflow_as_a_unit_joins_it_and_the_goal_is_met() {
        let fx = fixture();
        let id = "af_workflow";
        // A benign one-step workflow whose only agent (`recon`) is in the pool.
        write_workflow(
            &fx,
            "sweep",
            "name: sweep\n\
             inputs:\n  target: { type: string, required: true }\n\
             steps:\n  - id: only\n    agent: recon\n    prompt: \"scan {{ inputs.target }}\"\n",
        );

        // The mock stands in for the real `rupu workflow run`: at spawn it does
        // what the workflow's agent would -- reports a finding into the run's
        // POOLED scope. (This test proves the tool + dispatch, not a real run.)
        let ws = fx.workspace.clone();
        let launcher = Arc::new(
            ScriptedProcesses::scripted(vec![
                ProcState::Running,
                ProcState::Done(ProcOutcome {
                    output: "sweep found one issue".into(),
                    success: true,
                }),
            ])
            .with_on_spawn(move |launch| {
                let spec = unit(launch);
                assert_eq!(spec.kind, ChildKind::Workflow);
                let paths = CoveragePaths::new(&ws, &target_id(&ws, id));
                append_record(&paths, Ledger::Findings, &a_unit_finding("fnd_wf")).unwrap();
            }),
        );

        let captured: Captured = Arc::default();
        let mut o = opts(&fx, def_with_workflow_pool(&["sweep"]), id);
        o.lead.provider = injected(PickingLead::factory(captured.clone(), |i, req| match i {
            0 => tool_turn(
                "t0",
                "run_workflow",
                json!({ "workflow": "sweep", "inputs": { "target": "10.0.0.5" } }),
            ),
            1 => tool_turn(
                "t1",
                "join",
                json!({ "handle": DispatchingLead::handle_in(req), "timeout_secs": 30 }),
            ),
            _ => done_turn(),
        }));
        o.process_backend = Some(launcher.clone());
        let out = run_agentiflow(o).unwrap();

        // The workflow unit's finding satisfied the flow's goal via the pooled scope.
        assert_eq!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);
        let findings = std::fs::read_to_string(&pooled_paths(&fx, id).findings).unwrap();
        assert!(findings.contains("fnd_wf"), "{findings}");

        // Exactly one unit started: the workflow, bound to the def's engagement,
        // carrying the lead's inputs and no prompt.
        let spawned: Vec<Unit> = launcher.spawned().iter().map(unit).collect();
        assert_eq!(spawned.len(), 1, "{spawned:?}");
        assert_eq!(spawned[0].kind, ChildKind::Workflow);
        assert_eq!(spawned[0].name, "sweep");
        assert_eq!(spawned[0].prompt, None);
        assert_eq!(spawned[0].engagement, ["network"]);
        assert_eq!(spawned[0].participant, addr("sweep", 1));
        assert_eq!(
            spawned[0].inputs,
            [("target".to_string(), "10.0.0.5".to_string())]
        );

        // The lead got a handle back, and join returned the unit's outcome.
        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 3, "one model call per scripted turn");
        let handle = DispatchingLead::handle_in(&reqs[1]);
        assert!(handle.starts_with("ch_"), "{handle}");
        let after_join = request_texts(&reqs[2]);
        assert!(
            any_contains(&after_join, "sweep found one issue")
                && any_contains(&after_join, "\"status\":\"done\""),
            "{after_join:?}"
        );

        // The launcher recorded the unit as a workflow child, done.
        let unit = child_entry(&run_dir(&fx, id), &handle);
        assert_eq!(unit.started.kind, ChildKind::Workflow);
        assert_eq!(unit.started.name, "sweep");
        assert_eq!(unit.started.address, Some(addr("sweep", 1)));
        assert_eq!(unit.state(), rupu_tools::ChildState::Done);
        // A unit that finished by itself is not signalled at wind-down.
        assert!(launcher.terminated().is_empty());
    }

    #[test]
    fn run_workflow_fails_closed_on_every_bad_request_and_spawns_nothing() {
        let fx = fixture();
        let id = "af_workflow_refused";
        // Four workflows, each in the pool EXCEPT `unlisted`, each broken one way.
        write_workflow(
            &fx,
            "unlisted",
            "name: unlisted\nsteps:\n  - id: s\n    agent: recon\n    prompt: hi\n",
        );
        write_workflow(
            &fx,
            "wide",
            "name: wide\nsteps:\n  - id: s\n    agent: rogue\n    prompt: hi\n",
        );
        write_workflow(
            &fx,
            "gated",
            "name: gated\nsteps:\n  - id: g\n    approval:\n      required: true\n",
        );
        write_workflow(
            &fx,
            "needs-input",
            "name: needs-input\n\
             inputs:\n  target: { type: string, required: true }\n\
             steps:\n  - id: s\n    agent: recon\n    prompt: \"{{ inputs.target }}\"\n",
        );

        let launcher = Arc::new(ScriptedProcesses::scripted(vec![ProcState::Running]));
        let captured: Captured = Arc::default();
        let mut o = opts(
            &fx,
            def_with_workflow_pool(&["wide", "gated", "needs-input"]),
            id,
        );
        o.lead.provider = injected(PickingLead::factory(captured.clone(), |i, _| match i {
            0 => tool_turn("t0", "run_workflow", json!({ "workflow": "unlisted" })),
            1 => tool_turn("t1", "run_workflow", json!({ "workflow": "wide" })),
            2 => tool_turn("t2", "run_workflow", json!({ "workflow": "gated" })),
            3 => tool_turn("t3", "run_workflow", json!({ "workflow": "needs-input" })),
            _ => done_turn(),
        }));
        o.process_backend = Some(launcher.clone());
        let out = run_agentiflow(o).unwrap();

        // Nothing was ever started, so the goal could not be met.
        assert_ne!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);
        assert!(launcher.spawned().is_empty(), "{:?}", launcher.spawned());
        assert!(!run_dir(&fx, id).join("children.jsonl").exists());

        // The lead saw each refusal, naming its reason.
        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 5, "one model call per scripted turn");
        let reasons = [
            "workflow 'unlisted' is not in this flow's pool",
            "workflow 'wide' dispatches agents outside the pool: rogue",
            "v1 cannot run a gated or host/distribute workflow as a child (gated)",
            "input `target` is required",
        ];
        for (i, reason) in reasons.iter().enumerate() {
            let after = request_texts(&reqs[i + 1]);
            assert!(any_contains(&after, reason), "turn {i}: {after:?}");
        }
    }

    // ---- workflows.generate threaded through run_agentiflow -----------------

    /// A workflow whose only agent (`recon`) is in `def_with_recon_pool`'s pool.
    const GENERATED_WF: &str =
        "name: fresh-sweep\nsteps:\n  - id: only\n    agent: recon\n    prompt: scan\n";

    /// The names of the tools a request offered the lead.
    fn offered_tools(req: &rupu_providers::LlmRequest) -> Vec<&str> {
        req.tools.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn the_lead_generates_a_workflow_and_it_runs_as_a_file_backed_unit() {
        use crate::lead::{GenerationCapability, GenerationProviderFactory};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fx = fixture();
        let id = "af_generate";

        // The mock unit does what the real `rupu workflow run --file` would:
        // reports a finding into the run's POOLED scope at spawn.
        let ws = fx.workspace.clone();
        let launcher = Arc::new(
            ScriptedProcesses::scripted(vec![
                ProcState::Running,
                ProcState::Done(ProcOutcome {
                    output: "generated sweep found one issue".into(),
                    success: true,
                }),
            ])
            .with_on_spawn(move |launch| {
                let spec = unit(launch);
                assert_eq!(spec.kind, ChildKind::Workflow);
                let paths = CoveragePaths::new(&ws, &target_id(&ws, id));
                append_record(&paths, Ledger::Findings, &a_unit_finding("fnd_gen")).unwrap();
            }),
        );

        // The lead's authoring capability: every generation call gets a fresh
        // `MockProvider` that writes a valid, pool-only workflow.
        let minted = Arc::new(AtomicUsize::new(0));
        let counter = minted.clone();
        let factory: GenerationProviderFactory = Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Box::new(MockProvider::new(vec![ScriptedTurn::AssistantText {
                text: GENERATED_WF.into(),
                stop: rupu_agent::StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            }])) as Box<dyn rupu_providers::LlmProvider>
        });

        let captured: Captured = Arc::default();
        let mut o = opts(
            &fx,
            def_with_recon_pool("round: { ceiling: { rounds: 1 } }"),
            id,
        );
        o.lead.provider = injected(PickingLead::factory(captured.clone(), |i, req| match i {
            0 => tool_turn(
                "t0",
                "generate_workflow",
                json!({ "description": "sweep the exposed gateway" }),
            ),
            1 => tool_turn(
                "t1",
                "join",
                json!({ "handle": DispatchingLead::handle_in(req), "timeout_secs": 30 }),
            ),
            _ => done_turn(),
        }));
        o.process_backend = Some(launcher.clone());
        o.generation = Some(GenerationCapability {
            provider: "mock".into(),
            model: "mock-1".into(),
            factory,
        });
        let out = run_agentiflow(o).unwrap();

        // The generated workflow's finding satisfied the flow's goal.
        assert_eq!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);
        let findings = std::fs::read_to_string(&pooled_paths(&fx, id).findings).unwrap();
        assert!(findings.contains("fnd_gen"), "{findings}");
        assert_eq!(minted.load(Ordering::Relaxed), 1, "one generation call");

        // Exactly one unit started: a file-backed workflow unit bound to the
        // flow's engagement, with no prompt and no catalog id behind it.
        let spawned: Vec<Unit> = launcher.spawned().iter().map(unit).collect();
        assert_eq!(spawned.len(), 1, "{spawned:?}");
        assert_eq!(spawned[0].kind, ChildKind::Workflow);
        assert_eq!(spawned[0].name, "fresh-sweep");
        assert_eq!(spawned[0].prompt, None);
        assert_eq!(spawned[0].engagement, ["network"]);
        assert_eq!(spawned[0].participant, addr("fresh-sweep", 1));
        // The materialized file lives under the run dir, holds exactly what
        // the generator wrote, and parses.
        let file = spawned[0]
            .file
            .clone()
            .expect("a generated workflow is file-backed");
        assert_eq!(file.parent().unwrap(), run_dir(&fx, id).join("generated"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap().trim(),
            GENERATED_WF.trim()
        );
        assert_eq!(
            rupu_orchestrator::Workflow::parse_file(&file).unwrap().name,
            "fresh-sweep"
        );

        // The lead was offered the tool, got a handle back, and join returned
        // the unit's outcome for it.
        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 3, "one model call per scripted turn");
        assert!(
            offered_tools(&reqs[0]).contains(&"workflows.generate"),
            "{:?}",
            offered_tools(&reqs[0])
        );
        let after_generate = request_texts(&reqs[1]);
        assert!(
            any_contains(&after_generate, "\"generated_file\"")
                && any_contains(&after_generate, &addr("fresh-sweep", 1)),
            "{after_generate:?}"
        );
        let handle = DispatchingLead::handle_in(&reqs[1]);
        assert!(handle.starts_with("ch_"), "{handle}");
        let after_join = request_texts(&reqs[2]);
        assert!(
            any_contains(&after_join, "generated sweep found one issue")
                && any_contains(&after_join, "\"status\":\"done\""),
            "{after_join:?}"
        );

        // The launcher recorded it as a workflow child, done.
        let unit = child_entry(&run_dir(&fx, id), &handle);
        assert_eq!(unit.started.kind, ChildKind::Workflow);
        assert_eq!(unit.started.address, Some(addr("fresh-sweep", 1)));
        assert_eq!(unit.state(), rupu_tools::ChildState::Done);
    }

    #[test]
    fn without_a_generation_capability_the_lead_is_not_offered_generate_workflow() {
        let fx = fixture();
        let id = "af_no_generate";
        let launcher = Arc::new(ScriptedProcesses::scripted(vec![ProcState::Running]));

        let captured: Captured = Arc::default();
        let mut o = opts(
            &fx,
            def_with_recon_pool("round: { ceiling: { rounds: 1 } }"),
            id,
        );
        // The lead calls the tool anyway (a model can name a tool it was never
        // offered): it must come back as an unknown-tool error, spawning nothing.
        o.lead.provider = injected(PickingLead::factory(captured.clone(), |i, _| match i {
            0 => tool_turn(
                "t0",
                "generate_workflow",
                json!({ "description": "sweep the exposed gateway" }),
            ),
            _ => done_turn(),
        }));
        o.process_backend = Some(launcher.clone());
        assert!(o.generation.is_none());
        let out = run_agentiflow(o).unwrap();
        assert_ne!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2, "one model call per scripted turn");
        // Absence is proven twice: the advertised tool list omits it (while the
        // sibling unit tools are present, so the list is the real one)...
        let offered = offered_tools(&reqs[0]);
        assert!(!offered.contains(&"workflows.generate"), "{offered:?}");
        for sibling in ["dispatch", "join"] {
            assert!(offered.contains(&sibling), "{sibling} missing: {offered:?}");
        }
        // ...and invoking it anyway is refused as unknown.
        let after = request_texts(&reqs[1]);
        assert!(
            any_contains(&after, "unknown tool: generate_workflow"),
            "{after:?}"
        );
        assert!(launcher.spawned().is_empty(), "{:?}", launcher.spawned());
        assert!(!run_dir(&fx, id).join("generated").exists());
        assert!(!run_dir(&fx, id).join("children.jsonl").exists());
    }

    // ---- roster awareness + status / steering tools -----------------------

    /// Write one agent file under the fixture's global `agents/` dir.
    fn write_agent(fx: &Fixture, name: &str, description: &str) {
        let dir = fx.global.join("agents");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: {description}\ntools: [read_file]\n---\nYou are {name}.\n"),
        )
        .unwrap();
    }

    #[test]
    fn the_lead_sees_the_roster_steers_the_board_and_checks_goal_status() {
        let fx = fixture();
        let id = "af_roster";

        // The catalog: the two pool agents plus `scout`, which the pool does NOT
        // name -- so it can only reach the lead through `agents.list`, never
        // through the pool-scoped roster index.
        write_agent(&fx, "lead", "Runs the engagement.");
        write_agent(&fx, "recon", "Maps the exposed gateway surface.");
        write_agent(&fx, "scout", "Walks the legacy intranet pages.");

        // The mock unit reports a finding into the run's POOLED scope at spawn.
        let ws = fx.workspace.clone();
        let launcher = Arc::new(
            ScriptedProcesses::scripted(vec![ProcState::Running]).with_on_spawn(move |_| {
                let paths = CoveragePaths::new(&ws, &target_id(&ws, id));
                append_record(&paths, Ledger::Findings, &a_unit_finding("fnd_unit")).unwrap();
            }),
        );

        let (factory, captured) = capturing_factory(vec![vec![
            tool_turn("t0", "agents.list", json!({})),
            // Before any unit has reported: the goal is not yet met.
            tool_turn("t1", "goal.status", json!({})),
            tool_turn(
                "t2",
                "board.directive",
                json!({ "body": "prioritize the gateway" }),
            ),
            tool_turn(
                "t3",
                "dispatch",
                json!({ "agent": "recon", "prompt": "scan" }),
            ),
            // After the unit's finding is pooled: the goal is met.
            tool_turn("t4", "goal.status", json!({})),
            done_turn(),
        ]]);
        let mut o = opts(
            &fx,
            def_with_recon_pool("round: { ceiling: { rounds: 1 } }"),
            id,
        );
        o.lead.provider = injected(factory);
        o.process_backend = Some(launcher.clone());
        let out = run_agentiflow(o).unwrap();
        assert_eq!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 6, "one model call per scripted turn");

        // (a) The RosterCollector's pool index reached the model on its very
        // first call: the pool's agents, resolved against the catalog. `scout`
        // is in the catalog but not the pool, so it is absent here.
        let first = request_texts(&reqs[0]);
        assert!(
            any_contains(&first, "source: roster")
                && any_contains(&first, "Maps the exposed gateway surface."),
            "the roster index reaches the lead's first turn: {first:?}"
        );
        assert!(
            !any_contains(&first, "scout"),
            "the index is the pool, not the whole catalog: {first:?}"
        );
        // ...and is re-asserted every turn.
        assert!(any_contains(&request_texts(&reqs[5]), "source: roster"));

        // (b) `agents.list` ran for real: the whole catalog (including `scout`)
        // came back to the model after that turn.
        let after_list = request_texts(&reqs[1]);
        assert!(
            any_contains(&after_list, "Walks the legacy intranet pages."),
            "{after_list:?}"
        );

        // (c) `board.directive` wrote a standing directive, read back through a
        // FRESH board handle over the run dir.
        let directives = rupu_fleet::Board::new(run_dir(&fx, id))
            .read_directives()
            .unwrap();
        assert_eq!(directives.len(), 1, "{directives:?}");
        assert_eq!(directives[0].author, "lead");
        assert_eq!(directives[0].body, "prioritize the gateway");

        // (d) `goal.status` re-evaluated live: unmet before the unit's finding
        // was pooled, met after it.
        let before = request_texts(&reqs[2]);
        assert!(
            any_contains(&before, "\"id\":\"any-finding\"")
                && any_contains(&before, "\"satisfied\":false"),
            "{before:?}"
        );
        let after = request_texts(&reqs[5]);
        assert!(
            any_contains(&after, "\"id\":\"any-finding\"")
                && any_contains(&after, "\"satisfied\":true"),
            "{after:?}"
        );
        let findings = std::fs::read_to_string(&pooled_paths(&fx, id).findings).unwrap();
        assert!(findings.contains("fnd_unit"), "{findings}");
    }

    // ---- the verification gate, end to end ---------------------------------

    /// A definition whose single goal is "one CWE-94 finding, verified by the
    /// agent `verifier`", with that verifier (and a filer, `recon`) in the pool.
    fn def_with_verified_goal(extra: &str) -> AgentiflowDef {
        AgentiflowDef::parse_str(&format!(
            "name: itest\n\
             lead: lead\n\
             engagement_profiles: [network]\n\
             goals:\n  \
               - id: verified-rce\n    \
                 objective: \"Land one verified CWE-94 finding.\"\n    \
                 verify_with: verifier\n    \
                 target: {{ findings: {{ classification: \"CWE-94\" }}, count_gte: 1, verified: true }}\n\
             scope: {{ authorized: true }}\n\
             pool: {{ agents: [lead, recon, verifier] }}\n\
             {extra}"
        ))
        .unwrap()
    }

    /// The text of the latest `goal.status` result for `goal_id` the request carries.
    fn latest_goal_row(req: &rupu_providers::LlmRequest, goal_id: &str) -> Value {
        request_texts(req)
            .iter()
            .rev()
            .find(|t| t.contains(&format!("\"id\":\"{goal_id}\"")))
            .map(|t| serde_json::from_str::<Value>(t).expect("goal.status returns JSON"))
            .and_then(|rows| rows.as_array().and_then(|r| r.first().cloned()))
            .expect("a goal.status result reached the lead")
    }

    fn verify_as(finding_id: &str, status: VerificationStatus, by: (&str, &str)) -> VerifyInput {
        VerifyInput {
            finding_id: finding_id.into(),
            status,
            by_run: by.0.into(),
            by_agent: Some(by.1.into()),
            notes: None,
        }
    }

    #[test]
    fn a_verified_goal_is_met_only_once_an_independent_run_confirms_the_finding() {
        let fx = fixture();
        let id = "af_verify";

        // The mock units do what real ones would, at spawn, into the run's
        // POOLED scope: `recon` files a full finding as run_A; `verifier`
        // confirms it as run_B -- a different run, through the real write path.
        let ws = fx.workspace.clone();
        let launcher = Arc::new(
            ScriptedProcesses::scripted(vec![ProcState::Running]).with_on_spawn(move |launch| {
                let spec = unit(launch);
                let paths = CoveragePaths::new(&ws, &target_id(&ws, id));
                match spec.name.as_str() {
                    "recon" => {
                        let rec = full_finding("fnd_rce", "run_A", "CWE-94");
                        append_record(&paths, Ledger::Findings, &rec).unwrap();
                    }
                    "verifier" => {
                        let verdict = verify_as(
                            "fnd_rce",
                            VerificationStatus::Confirmed,
                            ("run_B", "verifier"),
                        );
                        verify_finding(&paths, &verdict).unwrap();
                    }
                    other => panic!("unexpected unit agent {other}"),
                }
            }),
        );

        let (factory, captured) = capturing_factory(vec![vec![
            tool_turn(
                "t0",
                "dispatch",
                json!({ "agent": "recon", "prompt": "find an RCE" }),
            ),
            // Filed, but nobody has verified it yet.
            tool_turn("t1", "goal.status", json!({})),
            tool_turn(
                "t2",
                "dispatch",
                json!({ "agent": "verifier", "prompt": "verify fnd_rce" }),
            ),
            // Independently confirmed.
            tool_turn("t3", "goal.status", json!({})),
            done_turn(),
        ]]);
        let mut o = opts(
            &fx,
            def_with_verified_goal("round: { ceiling: { rounds: 1 } }"),
            id,
        );
        o.lead.provider = injected(factory);
        o.process_backend = Some(launcher.clone());
        let out = run_agentiflow(o).unwrap();
        assert_eq!(out.stop, StopReason::GoalsMet, "{:?}", out.stop);

        let spawned: Vec<String> = launcher.spawned().iter().map(|s| unit(s).name).collect();
        assert_eq!(spawned, ["recon", "verifier"]);

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 5, "one model call per scripted turn");
        // Filed under run_A and not yet verified: the lead is told so, and who
        // has to verify it.
        let filed = latest_goal_row(&reqs[2], "verified-rce");
        assert_eq!(filed["satisfied"], false, "{filed}");
        assert_eq!(filed["current"], 0, "{filed}");
        let detail = filed["detail"].as_str().unwrap();
        assert!(
            detail.contains("1 matched, 0 verified")
                && detail.contains("1 awaiting verification by verifier"),
            "{detail}"
        );
        // After run_B's confirmation the same goal is met.
        let verified = latest_goal_row(&reqs[4], "verified-rce");
        assert_eq!(verified["satisfied"], true, "{verified}");
        assert_eq!(verified["current"], 1, "{verified}");
        assert!(
            verified["detail"]
                .as_str()
                .unwrap()
                .contains("1 matched, 1 verified"),
            "{verified}"
        );

        // The pooled ledger: one finding, filed by run_A, confirmed by run_B.
        let recs = read_findings(&pooled_paths(&fx, id)).unwrap();
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0].declared_by.run_id, "run_A");
        let v = recs[0]
            .report
            .as_ref()
            .unwrap()
            .verification
            .as_ref()
            .unwrap();
        assert_eq!(v.status, VerificationStatus::Confirmed);
        assert_eq!(v.by_run.as_deref(), Some("run_B"));
        assert_eq!(v.by_agent.as_deref(), Some("verifier"));
    }

    #[test]
    fn a_verified_goal_is_not_met_by_a_filed_self_verified_or_wrong_agent_finding() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fx = fixture();
        let id = "af_noverify";

        let self_refused = Arc::new(AtomicBool::new(false));
        let refused = self_refused.clone();
        let ws = fx.workspace.clone();
        let launcher = Arc::new(
            ScriptedProcesses::scripted(vec![ProcState::Running]).with_on_spawn(move |launch| {
                let spec = unit(launch);
                let paths = CoveragePaths::new(&ws, &target_id(&ws, id));
                match spec.name.as_str() {
                    "recon" => {
                        // Three findings, all filed by run_A.
                        for fid in ["fnd_self", "fnd_forged", "fnd_wrong"] {
                            let mut rec = full_finding(fid, "run_A", "CWE-94");
                            if fid == "fnd_forged" {
                                // A verdict written straight into the ledger,
                                // bypassing the write path: Confirmed, by the
                                // run that filed the finding.
                                rec.report.as_mut().unwrap().verification = Some(Verification {
                                    status: VerificationStatus::Confirmed,
                                    by_run: Some("run_A".into()),
                                    by_agent: Some("verifier".into()),
                                    notes: None,
                                });
                            }
                            append_record(&paths, Ledger::Findings, &rec).unwrap();
                        }
                    }
                    "verifier" => {
                        // run_A tries to verify its own finding: the write path
                        // refuses it.
                        let own = verify_as(
                            "fnd_self",
                            VerificationStatus::Confirmed,
                            ("run_A", "verifier"),
                        );
                        refused.store(
                            matches!(
                                verify_finding(&paths, &own),
                                Err(VerifyError::SelfVerification)
                            ),
                            Ordering::SeqCst,
                        );
                        // An independent run confirms -- but it is not the
                        // agent the goal names (`verifier`).
                        let other = verify_as(
                            "fnd_wrong",
                            VerificationStatus::Confirmed,
                            ("run_B", "somebody-else"),
                        );
                        verify_finding(&paths, &other).unwrap();
                    }
                    other => panic!("unexpected unit agent {other}"),
                }
            }),
        );

        let (factory, captured) = capturing_factory(vec![vec![
            tool_turn(
                "t0",
                "dispatch",
                json!({ "agent": "recon", "prompt": "find RCEs" }),
            ),
            tool_turn(
                "t1",
                "dispatch",
                json!({ "agent": "verifier", "prompt": "verify them" }),
            ),
            tool_turn("t2", "goal.status", json!({})),
            done_turn(),
        ]]);
        let mut o = opts(
            &fx,
            def_with_verified_goal("round: { ceiling: { rounds: 1 } }"),
            id,
        );
        o.lead.provider = injected(factory);
        o.process_backend = Some(launcher.clone());
        let out = run_agentiflow(o).unwrap();

        // Three CWE-94 findings are filed and none clears the gate: the flow
        // runs to its ceiling instead of reporting its goal met.
        assert_eq!(out.stop, StopReason::Ceiling, "{:?}", out.stop);
        assert!(
            self_refused.load(Ordering::SeqCst),
            "self-verification is refused at the write path"
        );

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 4, "one model call per scripted turn");
        let row = latest_goal_row(&reqs[3], "verified-rce");
        assert_eq!(row["satisfied"], false, "{row}");
        assert_eq!(row["current"], 0, "{row}");
        let detail = row["detail"].as_str().unwrap();
        assert!(
            detail.contains("3 matched, 0 verified")
                && detail.contains("3 awaiting verification by verifier"),
            "{detail}"
        );

        // The refused self-verdict left no trace on its finding.
        let recs = read_findings(&pooled_paths(&fx, id)).unwrap();
        let own = recs.iter().find(|r| r.id == "fnd_self").unwrap();
        assert!(own.report.as_ref().unwrap().verification.is_none());
    }

    #[test]
    fn a_listed_workflow_pool_is_taken_as_written_and_all_resolves_to_the_catalog() {
        let fx = fixture();
        let wf = fx.global.join("workflows");
        std::fs::create_dir_all(&wf).unwrap();
        std::fs::write(
            wf.join("sweep.yaml"),
            "name: Sweep\nsteps:\n  - id: only\n    agent: recon\n    prompt: hi\n",
        )
        .unwrap();
        let ctx =
            rupu_orchestrator::FsCatalog::new(fx.global.clone(), Some(fx.workspace.join(".rupu")));
        // A list is passed through untouched, even for an id the catalog lacks
        // (the collector marks it `(not found)`).
        let listed = WorkflowsSpec::List(vec!["sweep".into(), "ghost".into()]);
        assert_eq!(pool_workflow_ids(&listed, &ctx), ["sweep", "ghost"]);
        // `all` is the catalog's ids.
        let all = AgentiflowDef::parse_str(
            "name: n\nlead: lead\nengagement_profiles: [network]\n\
             goals:\n  - id: g\n    objective: o\n    target: { findings: {}, count_gte: 1 }\n\
             scope: { authorized: true }\npool: { agents: [lead], workflows: all }\n",
        )
        .unwrap()
        .pool
        .workflows;
        assert_eq!(pool_workflow_ids(&all, &ctx), ["sweep"]);
    }

    #[test]
    fn wind_down_terminates_a_unit_the_lead_left_running() {
        let fx = fixture();
        let id = "af_winddown";
        // The unit never finishes, and the lead dispatches it without joining.
        let launcher = Arc::new(ScriptedProcesses::scripted(vec![ProcState::Running]));
        let (factory, _captured) = capturing_factory(vec![vec![
            tool_turn(
                "t1",
                "dispatch",
                json!({ "agent": "recon", "prompt": "scan" }),
            ),
            done_turn(),
        ]]);
        let mut o = opts(
            &fx,
            def_with_recon_pool("round: { ceiling: { rounds: 1 } }"),
            id,
        );
        o.lead.provider = injected(factory);
        o.process_backend = Some(launcher.clone());
        let out = run_agentiflow(o).unwrap();
        assert_eq!(out.stop, StopReason::Ceiling, "{:?}", out.stop);

        let spawned: Vec<Unit> = launcher.spawned().iter().map(unit).collect();
        assert_eq!(spawned.len(), 1, "{spawned:?}");
        let units = rupu_launch::ledger::read(&run_dir(&fx, id));
        assert_eq!(units.len(), 1);
        assert_eq!(
            launcher.terminated(),
            [units[0].started.run_id.clone()],
            "the live unit was SIGTERMed when the run wound down"
        );
        assert_eq!(units[0].state(), rupu_tools::ChildState::Abandoned);
    }

    #[test]
    fn a_failed_validation_creates_nothing() {
        let fx = fixture();
        let mut def = def_with("");
        def.scope.authorized = false;
        let err = run_agentiflow(opts(&fx, def, "af_bad")).expect_err("rejected");
        assert!(matches!(err, AgentiflowError::Invalid(_)), "{err:?}");
        assert!(!run_dir(&fx, "af_bad").exists());
    }

    #[test]
    fn a_bad_ceiling_wall_clock_or_zero_turns_is_rejected_before_any_dir() {
        let fx = fixture();
        let bad = def_with("round: { ceiling: { wall_clock: \"soon\" } }");
        let err = run_agentiflow(opts(&fx, bad, "af_wc")).expect_err("rejected");
        assert!(err.to_string().contains("wall_clock"), "{err}");
        assert!(!run_dir(&fx, "af_wc").exists());

        let zero = def_with("round: { lead_max_turns: 0 }");
        let err = run_agentiflow(opts(&fx, zero, "af_zero")).expect_err("rejected");
        assert!(err.to_string().contains("lead_max_turns"), "{err}");
        assert!(!run_dir(&fx, "af_zero").exists());
    }

    #[test]
    fn an_existing_run_is_never_overwritten() {
        let fx = fixture();
        let id = "af_dup";
        seed_finding(&fx, id);
        run_agentiflow(opts(&fx, def_with(""), id)).unwrap();
        let before = std::fs::read(run_dir(&fx, id).join(RECORD_FILE)).unwrap();

        let err = run_agentiflow(opts(&fx, def_with(""), id)).expect_err("rejected");
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(
            std::fs::read(run_dir(&fx, id).join(RECORD_FILE)).unwrap(),
            before
        );
    }

    /// One lead round, then the ceiling stops the flow: the lead really runs
    /// (its per-round `block_on`), and the flow terminates without a seeded finding.
    const CEILING_ONE_ROUND: &str = "round: { ceiling: { rounds: 1 } }";

    #[test]
    fn running_from_inside_a_tokio_runtime_succeeds() {
        let fx = fixture();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let o = opts(&fx, def_with(CEILING_ONE_ROUND), "af_async");
        let out = rt.block_on(async move { run_agentiflow(o) });
        assert_eq!(out.expect("flow runs").stop, StopReason::Ceiling);
        assert!(run_dir(&fx, "af_async").exists());
    }

    #[test]
    fn running_from_spawn_blocking_succeeds() {
        let fx = fixture();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let o = opts(&fx, def_with(CEILING_ONE_ROUND), "af_spawnblk");
        let out = rt.block_on(async move {
            tokio::task::spawn_blocking(move || run_agentiflow(o))
                .await
                .unwrap()
        });
        assert_eq!(out.expect("flow runs").stop, StopReason::Ceiling);
        assert!(run_dir(&fx, "af_spawnblk").exists());
    }
}

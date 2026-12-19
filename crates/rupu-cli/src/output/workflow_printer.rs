//! Workflow run → line-stream printer wiring.
//!
//! `WorkflowPrinter` drives a `LineStreamPrinter` from a live workflow run:
//! it polls `run.json` for the active step so it can attach to that
//! transcript immediately, and it also watches `step_results.jsonl` for
//! completed-step metadata / fan-out summaries.
//!
//! Layout assumption (matches the orchestrator's on-disk format):
//! - `runs_dir/<run_id>/run.json` — status + metadata.
//! - `runs_dir/<run_id>/step_results.jsonl` — one line per completed step.
//!   Each line carries `transcript_path` (or empty for panel steps) plus
//!   per-panelist `items[]` for panels.
//! - Individual step / panelist transcripts live at the absolute paths
//!   referenced from those records.
//!
//! The poller also reads `run.json` to detect when the run transitions
//! to a terminal state (`completed` / `failed`) or an approval gate
//! (`awaiting_approval`). On `awaiting_approval` it fires the printer's
//! `approval_prompt` method and then calls back into the run-store to
//! approve or reject based on the user's response.

use super::{
    palette::Status as UiStatus, printer::LineStreamPrinter, SpinnerHandle, TranscriptTailer,
};
use crate::cmd::transcript::truncate_single_line;
use crate::cmd::ui::{LiveViewMode, UiPrefs};
use crate::output::palette::{self, BRAND, DIM};
use crate::output::printer::{usage_tally, visible_len, wrap_with_ansi, Prompted, StepUsage};
use crate::output::rich_payload::{
    render_assistant_content, render_payload, render_payload_preview_lines, render_tool_input,
    RenderedPayload,
};
use crate::output::viewport::ViewportState;
use crate::paths;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event as CrosstermEvent, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use rupu_orchestrator::{FindingRecord, ItemResultRecord, RunRecord, StepKind, StepResultRecord};
use rupu_transcript::Event as TxEvent;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Poll interval between run-status checks.
const POLL_MS: u64 = 250;
/// How long to wait for the run dir to appear before giving up.
const RUN_DIR_TIMEOUT_MS: u64 = 5_000;
/// How long to keep polling after RunComplete before declaring done.
const DRAIN_EXTRA_MS: u64 = 200;

/// Tracks an in-flight dispatch tool call so the matching `ToolResult`
/// can render the child / children inline. Single-child dispatches
/// carry the requested agent name; parallel dispatches need no extra
/// state because the result payload is keyed by the caller-chosen `id`.
enum InFlightDispatch {
    Single { agent: String },
    Parallel,
}

/// Per-step printer state for a non-panel (linear) step.
struct StepState {
    tailer: TranscriptTailer,
    run_id: String,
    step_id: String,
    agent: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    spinner: Option<SpinnerHandle>,
    /// In-flight dispatch tool calls keyed by `call_id`. Seeded by
    /// `ToolCall` events for `dispatch_agent` /
    /// `dispatch_agents_parallel`; consumed by the matching
    /// `ToolResult`. Other tool calls (bash, read_file, …) bypass this
    /// map and use the existing `printer.tool_call` summary line.
    dispatches: BTreeMap<String, InFlightDispatch>,
    promoted_actions: BTreeMap<String, (String, JsonValue)>,
}

#[derive(Debug, Clone)]
pub enum LiveWorkflowEvent {
    ToolSucceeded {
        run_id: String,
        step_id: String,
        tool: String,
        input: JsonValue,
    },
}

#[derive(Debug, Clone)]
pub struct LiveWorkflowRender {
    pub status: UiStatus,
    pub label: String,
    pub detail: Option<String>,
}

pub type LiveWorkflowEventHook =
    Arc<dyn Fn(&LiveWorkflowEvent) -> Option<LiveWorkflowRender> + Send + Sync>;

#[derive(Clone, PartialEq, Eq)]
struct WorkflowViewLine {
    status: UiStatus,
    text: String,
    continuation: bool,
    indent: usize,
    kind: WorkflowViewLineKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkflowViewLineKind {
    Event,
    TreeItem,
    TreeNote,
}

#[derive(Debug, Clone)]
struct CachedWorkflowRows {
    width: usize,
    rows: Vec<String>,
}

struct WorkflowInteractiveState {
    seen_step_results: usize,
    step_results: BTreeMap<String, StepResultRecord>,
    followed_step_id: Option<String>,
    followed_transcript_path: Option<PathBuf>,
    tailer: Option<TranscriptTailer>,
    active_transcript_indent: usize,
    lines: Vec<WorkflowViewLine>,
    line_row_cache: Vec<Option<CachedWorkflowRows>>,
    /// `RunComplete` token sum of the transcripts this view replayed —
    /// the static snapshot's total, where no run store is attached.
    total_tokens: u64,
    dispatches: BTreeMap<String, InFlightDispatch>,
    viewport: ViewportState,
    /// The live attach's spend source; `None` for the static snapshot.
    spend: Option<Arc<RunSpend>>,
}

impl WorkflowInteractiveState {
    fn new(skip_count: usize) -> Self {
        Self {
            seen_step_results: skip_count,
            step_results: BTreeMap::new(),
            followed_step_id: None,
            followed_transcript_path: None,
            tailer: None,
            active_transcript_indent: 0,
            lines: Vec::new(),
            line_row_cache: Vec::new(),
            total_tokens: 0,
            dispatches: BTreeMap::new(),
            viewport: ViewportState::default(),
            spend: None,
        }
    }

    fn with_spend(mut self, spend: Option<Arc<RunSpend>>) -> Self {
        self.spend = spend;
        self
    }

    /// The fold's `N tokens · $X.XX` for `step_id`, live attach only.
    fn step_tally(&self, step_id: &str) -> Option<String> {
        self.spend
            .as_ref()
            .and_then(|spend| spend.step_tally(step_id))
    }

    fn push_line(&mut self, status: UiStatus, text: impl Into<String>) {
        self.push_view_line(WorkflowViewLine {
            status,
            text: text.into(),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        });
    }

    fn push_view_line(&mut self, line: WorkflowViewLine) {
        self.lines.push(line);
        self.line_row_cache.push(None);
    }

    fn push_tree_item(&mut self, status: UiStatus, indent: usize, text: impl Into<String>) {
        self.push_view_line(WorkflowViewLine {
            status,
            text: text.into(),
            continuation: false,
            indent,
            kind: WorkflowViewLineKind::TreeItem,
        });
    }

    fn push_tree_note(&mut self, status: UiStatus, indent: usize, text: impl Into<String>) {
        self.push_view_line(WorkflowViewLine {
            status,
            text: text.into(),
            continuation: false,
            indent,
            kind: WorkflowViewLineKind::TreeNote,
        });
    }

    fn render_cached_line_rows(&mut self, index: usize, width: usize) -> &[String] {
        let cache_valid = self
            .line_row_cache
            .get(index)
            .and_then(|slot| slot.as_ref())
            .is_some_and(|cached| cached.width == width);
        if !cache_valid {
            let rows = render_workflow_view_line_rows(&self.lines[index], width);
            self.line_row_cache[index] = Some(CachedWorkflowRows { width, rows });
        }
        &self.line_row_cache[index]
            .as_ref()
            .expect("workflow row cache populated")
            .rows
    }
}

struct WorkflowRawModeGuard;

impl WorkflowRawModeGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for WorkflowRawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

struct WorkflowScreenGuard;

impl WorkflowScreenGuard {
    fn enter() -> io::Result<Self> {
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(Self)
    }
}

impl Drop for WorkflowScreenGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
    }
}

/// What `attach_and_print` returned. The caller decides what to do next:
/// `Done` and `Detached` and `Rejected` are terminal; `Approved` carries
/// the `awaited_step_id` so the caller can spin a resume run and re-attach
/// the printer to it.
#[derive(Debug, Clone)]
pub enum AttachOutcome {
    /// Run reached `completed` or `failed` while the printer was attached.
    Done,
    /// User pressed `q` (or unrecognized key) at an approval gate. The run
    /// itself is still in `awaiting_approval` on disk; the user can re-attach
    /// later via `rupu watch <run_id>`.
    Detached,
    /// User pressed `a`. The approval was persisted via `RunStore::approve`
    /// (status flipped to `Running`); the caller should now spawn a resumed
    /// run via `OrchestratorRunOpts::resume_from` and reattach the printer.
    Approved { awaited_step_id: String },
    /// User pressed `r`. The rejection was persisted; nothing more to run.
    Rejected,
    /// User requested cancellation of a running workflow.
    Cancelled,
    /// A gate decided out of band — in another process, while the prompt
    /// waited — and nothing has come to apply the decision: no live runner,
    /// no pending resume request, for [`TAKE_OVER_GRACE`]. The caller, the
    /// run's own `rupu workflow run`, resumes the run to apply the recorded
    /// decision(s) itself, exactly as after an inline decision, and
    /// re-attaches skipping the `seen_step_results` records already
    /// printed. Only when [`AttachOpts::take_over_decisions`] is set.
    TakeOver { seen_step_results: usize },
}

/// How long a gate decision recorded by another process may sit with
/// nothing applying it — no live runner, no pending resume request —
/// before the run's own `rupu workflow run` applies it itself
/// ([`AttachOutcome::TakeOver`]). Every decider rupu ships brings its own
/// runner (`rupu workflow approve|reject` resumes the run, the CP's resume
/// worker spawns `workflow resume`), which claims the run well within this;
/// the takeover is for a decision whose decider went away first. Either
/// way only one runner applies it: `RunStore::claim_runner` hands a second
/// one off to the first.
pub const TAKE_OVER_GRACE: Duration = Duration::from_secs(3);

/// Optional knobs for `attach_and_print`. Defaults preserve the
/// pre-resume behavior (print header, start from the first step record).
#[derive(Default, Clone)]
pub struct AttachOpts {
    /// When `true`, skip printing the workflow header. Used on resume
    /// attaches where the header is already on screen from the original
    /// invocation.
    pub skip_header: bool,
    /// Skip this many records from the start of `step_results.jsonl`
    /// before rendering. Used on resume to avoid re-printing prior steps
    /// that the user already saw.
    pub skip_count: usize,
    /// Optional sideband hook for selected live transcript events.
    pub live_event_hook: Option<LiveWorkflowEventHook>,
    /// Control live output density for workflow body rendering.
    pub view_mode: LiveViewMode,
    /// When `true`, do NOT print the terse `✓ <workflow> complete …` line on
    /// successful completion: the caller prints the shared completion summary
    /// (`output::run_summary`) right after the attach returns, which supersedes
    /// it. The failure line is deliberately still printed — it carries the
    /// run's `error:` text, which the summary does not. Default `false`
    /// preserves the terse line for `rupu watch` and shared-printer callers.
    pub suppress_done_line: bool,
    /// Prices the run's spend for the step and run footers (the operator's
    /// layered `[pricing]`; the default still carries the built-in table).
    pub pricing: rupu_config::PricingConfig,
    /// The attach belongs to the run's own invocation (`rupu workflow run`),
    /// which can resume the run: a gate decided elsewhere that nothing
    /// applies within [`TAKE_OVER_GRACE`] ends the attach with
    /// [`AttachOutcome::TakeOver`]. `false` (`rupu watch`) only follows.
    pub take_over_decisions: bool,
}

/// An attached run's spend, read from the shared usage fold
/// ([`rupu_cp::usage::run_usage`]: every usage-ledger row — units and
/// dispatched children included — plus a fold of any known transcript
/// without rows) and priced with the operator's config. The one source for
/// the step and run footers (spec 2026-09-29 §8); summing the followed
/// transcripts' `RunComplete.total_tokens` missed dispatch children and
/// compaction calls. `run_usage` is incremental, so asking at every step
/// close costs only the bytes appended since the last ask.
struct RunSpend {
    store: rupu_orchestrator::RunStore,
    run_id: String,
    pricing: rupu_config::PricingConfig,
}

impl RunSpend {
    fn new(runs_root: &Path, run_id: &str, pricing: &rupu_config::PricingConfig) -> Arc<Self> {
        Arc::new(Self {
            store: rupu_orchestrator::RunStore::new(runs_root.to_path_buf()),
            run_id: run_id.to_string(),
            pricing: pricing.clone(),
        })
    }

    /// `step_id`'s spend so far: every loop iteration, unit and dispatched
    /// child of that step.
    fn step(&self, step_id: &str) -> StepUsage {
        let usage = rupu_cp::usage::run_usage(&self.store, &self.run_id);
        let rows = usage.by_step.get(step_id).map_or(&[][..], Vec::as_slice);
        priced(rows, &self.pricing)
    }

    /// The whole run's spend.
    fn run(&self) -> StepUsage {
        let usage = rupu_cp::usage::run_usage(&self.store, &self.run_id);
        priced(&usage.rows, &self.pricing)
    }

    /// `N tokens · $X.XX` for a step line, `None` when it spent nothing.
    fn step_tally(&self, step_id: &str) -> Option<String> {
        let usage = self.step(step_id);
        (usage.tokens > 0).then(|| usage_tally(usage.tokens, usage.cost))
    }
}

fn priced(rows: &[rupu_transcript::UsageRow], pricing: &rupu_config::PricingConfig) -> StepUsage {
    let summary = rupu_cp::usage::summarize(rows, pricing);
    StepUsage {
        tokens: summary.total_tokens,
        cost: summary.cost_usd,
    }
}

/// Drive `printer` from a live or recently-finished workflow run.
pub fn attach_and_print(
    workflow_name: &str,
    run_id: &str,
    runs_dir: &Path,
    transcript_dir: &Path,
    printer: &mut LineStreamPrinter,
    run_store: &rupu_orchestrator::RunStore,
) -> io::Result<AttachOutcome> {
    attach_and_print_with(
        workflow_name,
        run_id,
        runs_dir,
        transcript_dir,
        printer,
        run_store,
        AttachOpts::default(),
    )
}

/// `attach_and_print` with extra knobs (resume support).
pub fn attach_and_print_with(
    workflow_name: &str,
    run_id: &str,
    runs_dir: &Path,
    transcript_dir: &Path,
    printer: &mut LineStreamPrinter,
    run_store: &rupu_orchestrator::RunStore,
    opts: AttachOpts,
) -> io::Result<AttachOutcome> {
    let run_dir = runs_dir.join(run_id);
    let run_json = run_dir.join("run.json");
    let step_results_log = run_dir.join("step_results.jsonl");

    // Wait for run.json to exist.
    let deadline = Instant::now() + Duration::from_millis(RUN_DIR_TIMEOUT_MS);
    loop {
        if run_json.is_file() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "run dir not found after {RUN_DIR_TIMEOUT_MS}ms: {}",
                run_dir.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Read `started_at` from run.json (used for the header and the
    // workflow_done duration calc). On resume the header itself is
    // suppressed but the value is still useful to keep the duration
    // referenced from the same anchor.
    let started_at = {
        let bytes = std::fs::read(&run_json)?;
        let rec: serde_json::Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let started_at_str = rec["started_at"].as_str().unwrap_or("");
        chrono::DateTime::parse_from_rfc3339(started_at_str)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now())
    };
    if !opts.skip_header {
        let stored = std::fs::read(&run_json)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["codename"].as_str().map(str::to_string));
        let codename = super::codename::display_codename(stored.as_deref(), run_id, None);
        printer.workflow_header(workflow_name, Some(&codename), run_id, started_at);
    }
    if let Some(record) = load_run_record(&run_json) {
        render_workflow_intro(printer, &record, opts.view_mode);
    }

    // Workflow-level liveness ticker. `step_results.jsonl` is appended
    // at step COMPLETION, so the per-step `start_ticker` inside
    // `step_start` only fires after the step has already finished —
    // by which point the printer drains the entire transcript at once
    // and the per-step ticker dies in milliseconds. To keep the user
    // visually informed during a long step, we arm a workflow-level
    // ticker upfront and re-arm it at the end of every poll iteration
    // (idempotent — `start_ticker` updates the message in place when
    // already running). Per-step `start_ticker` calls override the
    // message with `running <step_id>…`; their `stop_ticker` at step
    // close still tears it down, but the next iteration's re-arm
    // brings it back before the next sleep so the bottom row is
    // never empty during an in-flight workflow.
    printer.start_ticker(workflow_ticker_message(workflow_name, None));

    let mut seen_step_results: usize = opts.skip_count;
    let mut steps: Vec<StepState> = Vec::new();
    let spend = RunSpend::new(&run_store.root, run_id, &opts.pricing);
    // For the rendered phase separators: start at the same count so
    // resumed steps don't get an extra leading separator.
    let mut step_count: usize = opts.skip_count;

    let mut opened: BTreeSet<PathBuf> = BTreeSet::new();
    let mut orphan = OrphanWatch::new(opts.take_over_decisions);

    loop {
        let record = load_run_record(&run_json);
        if let Some(ref record) = record {
            ensure_active_step_attached(record, &mut opened, &mut steps, printer, &mut step_count);
        }

        drain_step_results(
            &step_results_log,
            transcript_dir,
            &mut seen_step_results,
            &mut opened,
            &mut steps,
            printer,
            &mut step_count,
            opts.view_mode,
            &spend,
        );

        for step in &mut steps {
            let events = step.tailer.drain();
            for ev in events {
                process_event(
                    ev,
                    step,
                    printer,
                    &spend,
                    opts.live_event_hook.as_ref(),
                    opts.view_mode,
                );
            }
        }

        let record = match record {
            Some(r) => r,
            None => {
                std::thread::sleep(Duration::from_millis(POLL_MS));
                continue;
            }
        };

        // Re-arm the workflow ticker before any terminal-status branch
        // takes us out of the loop. `start_ticker` updates the message
        // in place when already running, so this is cheap; it's
        // load-bearing only when a step's `step_done` just tore the
        // ticker down (which happens inside `process_event` above).
        printer.start_ticker(workflow_ticker_message(workflow_name, Some(&record)));

        match record.status {
            rupu_orchestrator::RunStatus::AwaitingApproval => {
                flush_all_tailers(&mut steps, printer, &spend, opts.view_mode);

                let step_id = record
                    .awaiting_step_id
                    .clone()
                    .unwrap_or_else(|| "approval_gate".to_string());
                let prompt = record
                    .approval_prompt
                    .clone()
                    .unwrap_or_else(|| "Approve this step?".to_string());

                // Tear down the workflow-level ticker before the
                // approval prompt — the prompt reads from stdin and
                // an animating bottom row would compete with the
                // cursor for that row's cells. Terminal-return paths
                // below also drop the ticker.
                printer.stop_ticker();
                let gate = GatePrompt {
                    run_id,
                    record: &record,
                    step_id: &step_id,
                    prompt: &prompt,
                    step_results_log: &step_results_log,
                };
                match gate.ask(printer, run_store, &mut orphan)? {
                    GateEnd::Outcome(outcome) => return Ok(outcome),
                    // Decided elsewhere, or the run moved on: follow it
                    // from here (the next poll sees where it went).
                    GateEnd::Moved => {
                        orphan.arm();
                        continue;
                    }
                    GateEnd::TakeOver => {
                        return Ok(AttachOutcome::TakeOver { seen_step_results });
                    }
                }
            }
            rupu_orchestrator::RunStatus::Completed => {
                std::thread::sleep(Duration::from_millis(DRAIN_EXTRA_MS));
                drain_step_results(
                    &step_results_log,
                    transcript_dir,
                    &mut seen_step_results,
                    &mut opened,
                    &mut steps,
                    printer,
                    &mut step_count,
                    opts.view_mode,
                    &spend,
                );
                flush_all_tailers(&mut steps, printer, &spend, opts.view_mode);

                printer.stop_ticker();
                if !opts.suppress_done_line {
                    let duration_ms = record
                        .finished_at
                        .map(|fin| (fin - started_at).num_milliseconds().max(0) as u64)
                        .unwrap_or(0);
                    let dur = Duration::from_millis(duration_ms);
                    printer.workflow_done_priced(workflow_name, run_id, dur, spend.run());
                }
                return Ok(AttachOutcome::Done);
            }
            rupu_orchestrator::RunStatus::Failed | rupu_orchestrator::RunStatus::Rejected => {
                std::thread::sleep(Duration::from_millis(DRAIN_EXTRA_MS));
                flush_all_tailers(&mut steps, printer, &spend, opts.view_mode);

                let err = record.error_message.as_deref().unwrap_or("unknown error");
                printer.stop_ticker();
                printer.workflow_failed(workflow_name, run_id, err);
                return Ok(AttachOutcome::Done);
            }
            // Cancelled on disk by another process (the CLI's `cancel`, `cp
            // serve`) while attached: terminal too — the record never leaves
            // this status, so polling on would never end.
            rupu_orchestrator::RunStatus::Cancelled => {
                std::thread::sleep(Duration::from_millis(DRAIN_EXTRA_MS));
                flush_all_tailers(&mut steps, printer, &spend, opts.view_mode);

                let reason = record.error_message.as_deref().unwrap_or("cancelled");
                printer.stop_ticker();
                printer.workflow_cancelled(workflow_name, run_id, reason);
                return Ok(AttachOutcome::Done);
            }
            _ => {
                if orphan.tick(run_store, &record) {
                    printer.gate_note(TAKE_OVER_NOTE);
                    return Ok(AttachOutcome::TakeOver { seen_step_results });
                }
            }
        }

        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
}

/// How the line printer's gate prompt ended.
enum GateEnd {
    /// The operator answered here; the attach returns this.
    Outcome(AttachOutcome),
    /// The gate stopped waiting without an answer from here — decided in
    /// another process, or the run ended or was cancelled — and the note
    /// saying so is printed. The attach follows the run from here.
    Moved,
    /// See [`AttachOutcome::TakeOver`].
    TakeOver,
}

/// Why a watched gate prompt stopped.
enum GateStop {
    /// The gate is no longer parked; the record that says so.
    Moved(Box<RunRecord>),
    /// See [`AttachOutcome::TakeOver`].
    TakeOver,
}

/// The line printer's prompt for one parked gate (`record`'s first).
struct GatePrompt<'a> {
    run_id: &'a str,
    record: &'a RunRecord,
    step_id: &'a str,
    prompt: &'a str,
    step_results_log: &'a Path,
}

impl GatePrompt<'_> {
    /// Ask the operator about the gate, watching the run record while the
    /// prompt waits (every [`crate::output::printer::PROMPT_WATCH_POLL`],
    /// through the store's stat-validated cache): a gate decided in another
    /// process (`rupu workflow approve|reject|cancel`, the CP), or a run
    /// that ended meanwhile, stops the prompt with one note saying so.
    ///
    /// An answer typed here is recorded through the store's decision APIs,
    /// which serialize under the run lock: when a decision made elsewhere
    /// got there first, this one is refused, nothing is applied twice, and
    /// the prompt ends as if it had been stopped.
    ///
    /// Stdin at EOF (`< /dev/null`, a closed pipe) answers nothing: the
    /// gate is left parked, saying so, and the attach detaches as it always
    /// has — every detached launcher (`cp serve`'s, SSH and node hosts)
    /// starts `rupu workflow run --plain` with a null stdin and relies on
    /// it ending at a park. A stdin that stays open without answering (a
    /// pipe nobody writes to) is waited on, and the watch above is what
    /// ends that wait.
    fn ask(
        &self,
        printer: &mut LineStreamPrinter,
        run_store: &rupu_orchestrator::RunStore,
        orphan: &mut OrphanWatch,
    ) -> io::Result<GateEnd> {
        let gate = self.record.awaiting_step_id.as_deref();
        let mut watch = || -> Option<GateStop> {
            let record = run_store.load(self.run_id).ok()?;
            if !gate_still_parked(&record, gate) {
                return Some(GateStop::Moved(Box::new(record)));
            }
            orphan
                .tick(run_store, &record)
                .then_some(GateStop::TakeOver)
        };
        loop {
            let ch = match printer.approval_prompt_watched(self.step_id, self.prompt, &mut watch)? {
                Prompted::Stopped(stop) => return Ok(self.stopped(printer, run_store, stop)),
                Prompted::Answer(Some(ch)) => ch,
                Prompted::Answer(None) => {
                    printer.gate_note(&format!(
                        "stdin is closed, so nothing here can answer — gate `{}` stays parked; \
                         decide it with `rupu workflow approve {}` (or `reject`)",
                        self.step_id, self.run_id
                    ));
                    return Ok(GateEnd::Outcome(self.detach()));
                }
            };
            match ch {
                'v' | 'V' => {
                    let groups = load_findings_groups(self.step_results_log, self.step_id);
                    printer.print_findings(&groups);
                }
                'a' | 'A' => return self.approve(printer, run_store, &whoami::username()),
                'r' | 'R' => {
                    let reason = match printer.reject_reason_prompt_watched(&mut watch)? {
                        Prompted::Stopped(stop) => {
                            return Ok(self.stopped(printer, run_store, stop))
                        }
                        // Backed out of the reason: ask again.
                        Prompted::Answer(None) => continue,
                        Prompted::Answer(Some(reason)) => reason,
                    };
                    let reason = if reason.is_empty() {
                        "rejected by operator"
                    } else {
                        &reason
                    };
                    let approver = whoami::username();
                    if let Err(e) = run_store.reject_gate(
                        self.run_id,
                        &approver,
                        reason,
                        chrono::Utc::now(),
                        gate,
                    ) {
                        return self.refused(printer, run_store, "reject", e);
                    }
                    println!("Gate `{}` rejected.", self.step_id);
                    return Ok(GateEnd::Outcome(AttachOutcome::Rejected));
                }
                _ => return Ok(GateEnd::Outcome(self.detach())),
            }
        }
    }

    /// The operator's `a`: approve the gate this prompt shows — one of
    /// several when concurrent paths parked together (spec §7); the others
    /// stay parked.
    fn approve(
        &self,
        printer: &mut LineStreamPrinter,
        run_store: &rupu_orchestrator::RunStore,
        approver: &str,
    ) -> io::Result<GateEnd> {
        match run_store.approve_gate(
            self.run_id,
            approver,
            chrono::Utc::now(),
            self.record.awaiting_step_id.as_deref(),
        ) {
            // Don't print step_done — the resumed run will dispatch the same
            // step's agent and emit a real footer. Hand control back to the
            // caller so it can spawn the resume.
            Ok(_) => Ok(GateEnd::Outcome(AttachOutcome::Approved {
                awaited_step_id: self.step_id.to_string(),
            })),
            Err(e) => self.refused(printer, run_store, "approve", e),
        }
    }

    fn detach(&self) -> AttachOutcome {
        println!();
        println!("Detached from run. It is still awaiting approval.");
        println!("Re-attach with: rupu watch {}", self.run_id);
        AttachOutcome::Detached
    }

    fn stopped(
        &self,
        printer: &mut LineStreamPrinter,
        run_store: &rupu_orchestrator::RunStore,
        stop: GateStop,
    ) -> GateEnd {
        match stop {
            GateStop::Moved(record) => {
                printer.gate_note(&gate_moved_note(
                    run_store,
                    &record,
                    self.step_id,
                    self.record.awaiting_since,
                ));
                GateEnd::Moved
            }
            GateStop::TakeOver => {
                printer.gate_note(TAKE_OVER_NOTE);
                GateEnd::TakeOver
            }
        }
    }

    /// The store refused this prompt's decision. When that is because the
    /// gate is no longer parked — another process decided it first, or the
    /// run ended — the refusal is not an error: the first decision stands
    /// and the prompt ends as if stopped. Anything else fails the attach,
    /// as before.
    fn refused(
        &self,
        printer: &mut LineStreamPrinter,
        run_store: &rupu_orchestrator::RunStore,
        verb: &str,
        e: rupu_orchestrator::ApprovalError,
    ) -> io::Result<GateEnd> {
        match run_store.load(self.run_id) {
            Ok(record) if !gate_still_parked(&record, self.record.awaiting_step_id.as_deref()) => {
                printer.gate_note(&format!(
                    "{verb} not recorded — {}",
                    gate_moved_note(run_store, &record, self.step_id, self.record.awaiting_since)
                ));
                Ok(GateEnd::Moved)
            }
            _ => {
                eprintln!("rupu: {verb} failed: {e}");
                Err(io::Error::other(e.to_string()))
            }
        }
    }
}

/// Printed when the attach hands the run back to its invocation to apply
/// a decision nothing else is applying ([`AttachOutcome::TakeOver`]).
const TAKE_OVER_NOTE: &str =
    "nothing is applying the gate decision recorded elsewhere — applying it here";

/// Whether `record` still has `gate` parked: the run is awaiting approval
/// and the gate is in its parked set (`None` — a record that names no gate
/// — only checks the status).
fn gate_still_parked(record: &RunRecord, gate: Option<&str>) -> bool {
    record.status == rupu_orchestrator::RunStatus::AwaitingApproval
        && gate.is_none_or(|id| record.awaiting_gates().iter().any(|g| g.step_id == id))
}

/// A decision on a gate, as far as the run's files say who made it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenDecision {
    verdict: String,
    via: String,
    approver: Option<String>,
    reason: Option<String>,
}

/// The decision taken on gate `step_id` since it parked (`parked_since`),
/// wherever the run's files keep it: recorded for a runner and not applied
/// yet, a legacy rejection's cleanup marker, or — applied already, a fast
/// decider's runner having resumed the run between two polls — the gate's
/// own decision row in `step_results.jsonl`.
fn seen_decision(
    run_store: &rupu_orchestrator::RunStore,
    record: &RunRecord,
    step_id: &str,
    parked_since: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<SeenDecision> {
    if let Some(d) = record.pending_decision(step_id) {
        return Some(SeenDecision {
            verdict: d.verdict.as_str().to_string(),
            via: d.via.clone(),
            approver: d.approver.clone(),
            reason: d.reason.clone(),
        });
    }
    if let Some(m) = record
        .reject_cleanup_pending
        .as_ref()
        .filter(|m| m.step_id == step_id)
    {
        return Some(SeenDecision {
            verdict: "rejected".into(),
            via: m.via.clone(),
            approver: m.approver.clone(),
            reason: Some(m.reason.clone()),
        });
    }
    let rows = run_store.read_step_results(&record.id).ok()?;
    rows.iter()
        .rev()
        .filter(|r| r.step_id == step_id && r.kind == rupu_orchestrator::StepKind::ApprovalGate)
        .find_map(|r| {
            let out: serde_json::Value = serde_json::from_str(&r.output).ok()?;
            let decided_at = out["decided_at"]
                .as_str()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())?;
            if parked_since.is_some_and(|since| decided_at < since) {
                // An earlier iteration's decision (a gate in a loop).
                return None;
            }
            let text = |key: &str| out[key].as_str().map(str::to_string);
            Some(SeenDecision {
                verdict: text("decision")?,
                via: text("via").unwrap_or_else(|| "human".into()),
                approver: text("approver"),
                reason: text("reason"),
            })
        })
}

/// [`moved_note`] for gate `step_id` of `record`, with the decision the
/// run's files hold on it ([`seen_decision`]).
fn gate_moved_note(
    run_store: &rupu_orchestrator::RunStore,
    record: &RunRecord,
    step_id: &str,
    parked_since: Option<chrono::DateTime<chrono::Utc>>,
) -> String {
    moved_note(
        record,
        step_id,
        seen_decision(run_store, record, step_id, parked_since).as_ref(),
    )
}

/// One line saying what became of gate `step_id` while a prompt waited on
/// it here: who decided it and how (`decision`), or else how the run moved
/// on or ended.
fn moved_note(record: &RunRecord, step_id: &str, decision: Option<&SeenDecision>) -> String {
    use rupu_orchestrator::RunStatus;
    if let Some(d) = decision {
        let by = match d.approver.as_deref().filter(|a| !a.is_empty()) {
            Some(a) => format!(" by {a} (via {})", d.via),
            None => format!(" (via {})", d.via),
        };
        let reason = d
            .reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .map(|r| format!(": {r}"))
            .unwrap_or_default();
        return format!("gate `{step_id}` was {} elsewhere{by}{reason}", d.verdict);
    }
    let error = record
        .error_message
        .as_deref()
        .filter(|e| !e.is_empty())
        .map(|e| format!(": {e}"))
        .unwrap_or_default();
    match record.status {
        RunStatus::Cancelled => {
            format!("the run was cancelled elsewhere while gate `{step_id}` waited{error}")
        }
        RunStatus::Rejected => {
            format!("the run was rejected elsewhere while gate `{step_id}` waited{error}")
        }
        RunStatus::Completed | RunStatus::Failed => format!(
            "the run ended `{}` while gate `{step_id}` waited{error}",
            record.status.as_str()
        ),
        status => format!(
            "gate `{step_id}` was decided elsewhere; the run is `{}` again",
            status.as_str()
        ),
    }
}

/// Watches, after a gate was decided elsewhere, for that decision to sit
/// with nothing applying it — see [`AttachOutcome::TakeOver`]. Inert until
/// [`arm`](Self::arm)ed, and for an attach that may not take over.
struct OrphanWatch {
    enabled: bool,
    armed: bool,
    since: Option<Instant>,
}

impl OrphanWatch {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            armed: false,
            since: None,
        }
    }

    /// A gate this attach prompted for was decided elsewhere.
    fn arm(&mut self) {
        self.armed = self.enabled;
    }

    /// Whether `record`'s recorded gate decisions have had nothing to apply
    /// them for [`TAKE_OVER_GRACE`]: no live runner, and no resume
    /// requested or claimed (the CP's resume worker is on its way).
    fn tick(&mut self, run_store: &rupu_orchestrator::RunStore, record: &RunRecord) -> bool {
        use rupu_orchestrator::RunStatus;
        if !self.armed {
            return false;
        }
        let orphaned = matches!(
            record.status,
            RunStatus::Running | RunStatus::AwaitingApproval
        ) && !record.gate_decisions.is_empty()
            && record.resume_requested_at.is_none()
            && record.resume_claimed_at.is_none()
            && run_store.live_runner(record).is_none();
        if !orphaned {
            self.since = None;
            return false;
        }
        self.since.get_or_insert_with(Instant::now).elapsed() >= TAKE_OVER_GRACE
    }
}

/// Retained interactive workflow view for direct `rupu workflow run`.
///
/// This path is intentionally scoped to the primary CLI workflow run
/// surface. It keeps resize-safe rendering for the long-running live
/// view without changing the line-stream printer used by non-interactive
/// surfaces or shared-printer callers such as autoflow.
pub fn attach_and_render_interactive_with(
    workflow_name: &str,
    run_id: &str,
    runs_dir: &Path,
    run_store: &rupu_orchestrator::RunStore,
    opts: AttachOpts,
) -> io::Result<AttachOutcome> {
    let run_dir = runs_dir.join(run_id);
    let run_json = run_dir.join("run.json");
    let step_results_log = run_dir.join("step_results.jsonl");

    let deadline = Instant::now() + Duration::from_millis(RUN_DIR_TIMEOUT_MS);
    loop {
        if run_json.is_file() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "run dir not found after {RUN_DIR_TIMEOUT_MS}ms: {}",
                run_dir.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let started_at = {
        let bytes = std::fs::read(&run_json)?;
        let rec: serde_json::Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let started_at_str = rec["started_at"].as_str().unwrap_or("");
        chrono::DateTime::parse_from_rfc3339(started_at_str)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now())
    };

    let spend = RunSpend::new(&run_store.root, run_id, &opts.pricing);
    let (final_outcome, final_record) = {
        let _raw_mode = WorkflowRawModeGuard::enter()?;
        let _screen = WorkflowScreenGuard::enter()?;
        let prefs = retained_workflow_ui_prefs().unwrap_or_else(|_| {
            UiPrefs::resolve(
                &rupu_config::UiConfig::default(),
                false,
                None,
                None,
                Some(opts.view_mode),
            )
        });
        let mut view_mode = opts.view_mode;
        let mut state =
            WorkflowInteractiveState::new(opts.skip_count).with_spend(Some(Arc::clone(&spend)));
        let mut last_rows: Vec<String> = Vec::new();
        let mut orphan = OrphanWatch::new(opts.take_over_decisions);
        // The gate the view last showed parked: when it stops being parked
        // without a key from here, it was decided elsewhere (or the run
        // ended) — said once in the feed, and the view follows the run.
        let mut shown_gate: Option<String> = None;
        let mut shown_since: Option<chrono::DateTime<chrono::Utc>> = None;

        loop {
            let Some(record) = load_run_record(&run_json) else {
                std::thread::sleep(Duration::from_millis(POLL_MS));
                continue;
            };
            if let Some(gate) = shown_gate.take() {
                if gate_still_parked(&record, Some(&gate)) {
                    shown_gate = Some(gate);
                } else {
                    state.push_line(
                        UiStatus::Awaiting,
                        gate_moved_note(run_store, &record, &gate, shown_since),
                    );
                    orphan.arm();
                }
            }
            if shown_gate.is_none()
                && record.status == rupu_orchestrator::RunStatus::AwaitingApproval
            {
                shown_gate = record.awaiting_step_id.clone();
                shown_since = record.awaiting_since;
            }
            if orphan.tick(run_store, &record) {
                state.push_line(UiStatus::Awaiting, TAKE_OVER_NOTE);
                break (
                    AttachOutcome::TakeOver {
                        seen_step_results: state.seen_step_results,
                    },
                    Some(record),
                );
            }

            drain_step_results_interactive(&step_results_log, &mut state, view_mode, &prefs);
            follow_active_transcript(&record, &mut state, view_mode, &prefs);
            drain_workflow_transcript_events(&mut state, view_mode, &prefs);

            let rows =
                build_workflow_screen_rows(workflow_name, &record, &mut state, view_mode, &prefs);
            if rows != last_rows {
                render_workflow_screen_rows(&rows)?;
                last_rows = rows;
            }

            match record.status {
                rupu_orchestrator::RunStatus::AwaitingApproval => {
                    if event::poll(Duration::from_millis(POLL_MS))? {
                        match event::read()? {
                            CrosstermEvent::Resize(_, _) => {}
                            CrosstermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                                if let Some(action) =
                                    handle_workflow_navigation_keypress(&record, &mut state, key)
                                {
                                    match action {
                                        WorkflowNavAction::Handled => {}
                                        WorkflowNavAction::ToggleView => {
                                            let viewport = state.viewport.clone();
                                            view_mode = view_mode.toggled();
                                            state = rebuild_workflow_interactive_state(
                                                &record,
                                                &step_results_log,
                                                opts.skip_count,
                                                view_mode,
                                                &prefs,
                                                Some(Arc::clone(&spend)),
                                            );
                                            state.viewport = viewport;
                                        }
                                        WorkflowNavAction::Cancel => {
                                            break (AttachOutcome::Cancelled, Some(record));
                                        }
                                    }
                                    continue;
                                }
                                if let Some(outcome) = handle_workflow_approval_keypress(
                                    run_id,
                                    &record,
                                    &step_results_log,
                                    run_store,
                                    &mut state,
                                    key,
                                )? {
                                    break (outcome, Some(record));
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                // `Cancelled`: on disk by another process while attached —
                // terminal like the rest; the record never leaves it.
                rupu_orchestrator::RunStatus::Completed
                | rupu_orchestrator::RunStatus::Failed
                | rupu_orchestrator::RunStatus::Rejected
                | rupu_orchestrator::RunStatus::Cancelled => {
                    std::thread::sleep(Duration::from_millis(DRAIN_EXTRA_MS));
                    drain_step_results_interactive(
                        &step_results_log,
                        &mut state,
                        view_mode,
                        &prefs,
                    );
                    drain_workflow_transcript_events(&mut state, view_mode, &prefs);

                    let final_rows = build_workflow_screen_rows(
                        workflow_name,
                        &record,
                        &mut state,
                        view_mode,
                        &prefs,
                    );
                    if final_rows != last_rows {
                        render_workflow_screen_rows(&final_rows)?;
                    }
                    break (AttachOutcome::Done, Some(record));
                }
                _ => {
                    if event::poll(Duration::from_millis(POLL_MS))? {
                        match event::read()? {
                            CrosstermEvent::Resize(_, _) => {}
                            CrosstermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                                if let Some(action) =
                                    handle_workflow_navigation_keypress(&record, &mut state, key)
                                {
                                    match action {
                                        WorkflowNavAction::Handled => {}
                                        WorkflowNavAction::ToggleView => {
                                            let viewport = state.viewport.clone();
                                            view_mode = view_mode.toggled();
                                            state = rebuild_workflow_interactive_state(
                                                &record,
                                                &step_results_log,
                                                opts.skip_count,
                                                view_mode,
                                                &prefs,
                                                Some(Arc::clone(&spend)),
                                            );
                                            state.viewport = viewport;
                                        }
                                        WorkflowNavAction::Cancel => {
                                            break (AttachOutcome::Cancelled, Some(record));
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    };

    if let Some(record) = final_record {
        let mut printer = LineStreamPrinter::new();
        match final_outcome {
            AttachOutcome::Done => match record.status {
                // Suppressed-Completed falls through to the `_ => {}` arm
                // (prints nothing): the caller emits the shared summary.
                rupu_orchestrator::RunStatus::Completed if !opts.suppress_done_line => {
                    let duration_ms = record
                        .finished_at
                        .map(|fin| (fin - started_at).num_milliseconds().max(0) as u64)
                        .unwrap_or(0);
                    printer.workflow_done_priced(
                        workflow_name,
                        run_id,
                        Duration::from_millis(duration_ms),
                        spend.run(),
                    );
                }
                rupu_orchestrator::RunStatus::Failed | rupu_orchestrator::RunStatus::Rejected => {
                    printer.workflow_failed(
                        workflow_name,
                        run_id,
                        record.error_message.as_deref().unwrap_or("unknown error"),
                    );
                }
                rupu_orchestrator::RunStatus::Cancelled => {
                    printer.workflow_cancelled(
                        workflow_name,
                        run_id,
                        record.error_message.as_deref().unwrap_or("cancelled"),
                    );
                }
                _ => {}
            },
            AttachOutcome::Detached => {
                println!("Detached from run. It is still waiting on approval.");
                println!("Re-attach with: rupu watch {run_id}");
            }
            AttachOutcome::Approved { .. }
            | AttachOutcome::Rejected
            | AttachOutcome::Cancelled
            | AttachOutcome::TakeOver { .. } => {}
        }
    }

    Ok(final_outcome)
}

fn rebuild_workflow_interactive_state(
    record: &RunRecord,
    step_results_log: &Path,
    skip_count: usize,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
    spend: Option<Arc<RunSpend>>,
) -> WorkflowInteractiveState {
    let mut state = WorkflowInteractiveState::new(skip_count).with_spend(spend);
    replay_step_results_interactive(step_results_log, &mut state, view_mode, prefs);
    follow_active_transcript(record, &mut state, view_mode, prefs);
    drain_workflow_transcript_events(&mut state, view_mode, prefs);
    state
}

// ── Internal helpers ──────────────────────────────────────────────────────────

fn load_run_record(run_json: &Path) -> Option<RunRecord> {
    let bytes = std::fs::read(run_json).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn follow_active_transcript(
    record: &RunRecord,
    state: &mut WorkflowInteractiveState,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    let desired_path = record.active_step_transcript_path.clone();
    if desired_path == state.followed_transcript_path {
        return;
    }
    drain_workflow_transcript_events(state, view_mode, prefs);
    state.followed_step_id = record.active_step_id.clone();
    state.followed_transcript_path = desired_path.clone();
    state.tailer = desired_path.map(TranscriptTailer::new);
    state.active_transcript_indent = 1;
    state.dispatches.clear();
    if let Some(step_id) = record.active_step_id.as_deref() {
        let detail = record.active_step_agent.as_deref().unwrap_or("running");
        state.push_tree_item(
            UiStatus::Working,
            0,
            retained_tree_item_text(UiStatus::Working, step_id, detail),
        );
    }
}

fn load_step_result_records(log: &Path) -> Vec<StepResultRecord> {
    let Ok(bytes) = std::fs::read(log) else {
        return Vec::new();
    };
    bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_slice::<StepResultRecord>(line).ok())
        .collect()
}

fn replay_step_results_interactive(
    log: &Path,
    state: &mut WorkflowInteractiveState,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    let records = load_step_result_records(log);
    state.seen_step_results = records.len();
    for rec in records {
        state.step_results.insert(rec.step_id.clone(), rec.clone());
        if rec.skipped {
            state.push_line(UiStatus::Skipped, format!("skipped  ·  {}", rec.step_id));
            continue;
        }
        replay_step_result_history(state, &rec, view_mode, prefs);
    }
}

fn replay_step_result_history(
    state: &mut WorkflowInteractiveState,
    rec: &StepResultRecord,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    match rec.kind {
        StepKind::Linear
        | StepKind::Branch
        | StepKind::Split
        | StepKind::Join
        | StepKind::Loop
        | StepKind::Action
        | StepKind::ApprovalGate
        // I-39: an unrecognized future kind falls back to the generic
        // linear rendering, never a panic.
        | StepKind::Unknown => replay_linear_step_history(state, rec, view_mode, prefs),
        // A `run:` step is fan-out iff it actually produced units; a
        // linear one renders like any other single-result step.
        StepKind::Run if rec.items.is_empty() => {
            replay_linear_step_history(state, rec, view_mode, prefs)
        }
        StepKind::ForEach | StepKind::Parallel | StepKind::Panel | StepKind::Run => {
            append_step_result_lines(state, rec, view_mode, prefs)
        }
    }
}

fn replay_linear_step_history(
    state: &mut WorkflowInteractiveState,
    rec: &StepResultRecord,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    let events = transcript_events_for_path(&rec.transcript_path);
    let mut summary = summarize_compact_child_events(&events);
    if !rec.success && summary.error.is_none() {
        summary.error = Some("step failed".into());
    }
    let status = if rec.success {
        UiStatus::Complete
    } else {
        UiStatus::Failed
    };
    state.total_tokens += summary.total_tokens;
    // Live attach: the step's spend from the fold (dispatch children and
    // compaction included, priced); the static snapshot keeps the
    // transcript's own `RunComplete` count.
    let detail = match state.step_tally(&rec.step_id) {
        Some(tally) => format!(
            "{}  ·  {tally}",
            compact_child_detail(
                status,
                &summary.provider,
                &summary.model,
                summary.duration_ms,
                0,
                None,
            )
        ),
        None => compact_child_detail(
            status,
            &summary.provider,
            &summary.model,
            summary.duration_ms,
            summary.total_tokens,
            None,
        ),
    };
    state.push_tree_item(
        status,
        0,
        retained_tree_item_text(status, &rec.step_id, &detail),
    );
    if matches!(view_mode, LiveViewMode::Compact | LiveViewMode::Full) {
        for event in &events {
            for line in workflow_transcript_event_lines(event, view_mode, prefs) {
                state.push_view_line(WorkflowViewLine {
                    indent: line.indent + 1,
                    ..line
                });
            }
        }
    } else if !rec.success {
        let reason = summary.error.as_deref().unwrap_or("step failed");
        state.push_tree_note(
            UiStatus::Failed,
            1,
            retained_tree_note_text(
                UiStatus::Failed,
                &format!("error  {}", truncate_single_line(reason, 88)),
            ),
        );
    } else if view_mode == LiveViewMode::Focused {
        if let Some(note) = compact_child_note(&summary) {
            state.push_tree_note(
                UiStatus::Active,
                1,
                retained_tree_note_text(UiStatus::Active, &note),
            );
        }
    }
}

fn transcript_events_for_path(path: &Path) -> Vec<TxEvent> {
    if path.as_os_str().is_empty() || !path.exists() {
        return Vec::new();
    }
    TranscriptTailer::new(path).drain()
}

fn drain_workflow_transcript_events(
    state: &mut WorkflowInteractiveState,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    if let Some(tailer) = state.tailer.as_mut() {
        for event in tailer.drain() {
            if let TxEvent::RunComplete { total_tokens, .. } = &event {
                state.total_tokens += *total_tokens;
            }
            match &event {
                TxEvent::ToolCall {
                    call_id,
                    tool,
                    input,
                } => match tool.as_str() {
                    "dispatch_agent" => {
                        let agent = input
                            .get("agent")
                            .and_then(|value| value.as_str())
                            .unwrap_or("?")
                            .to_string();
                        state
                            .dispatches
                            .insert(call_id.clone(), InFlightDispatch::Single { agent });
                    }
                    "dispatch_agents_parallel" => {
                        state
                            .dispatches
                            .insert(call_id.clone(), InFlightDispatch::Parallel);
                    }
                    _ => {}
                },
                TxEvent::ToolResult {
                    call_id,
                    output,
                    error,
                    ..
                } => {
                    if let Some(dispatch) = state.dispatches.remove(call_id) {
                        let nested = match dispatch {
                            InFlightDispatch::Single { agent } => retained_dispatch_child_lines(
                                &agent,
                                output,
                                error.as_deref(),
                                prefs,
                                view_mode,
                                state.active_transcript_indent + 1,
                            ),
                            InFlightDispatch::Parallel => retained_dispatch_children_lines(
                                output,
                                prefs,
                                view_mode,
                                state.active_transcript_indent + 1,
                            ),
                        };
                        if !nested.is_empty() {
                            for line in nested {
                                state.push_view_line(line);
                            }
                            continue;
                        }
                    }
                }
                _ => {}
            }
            for line in workflow_transcript_event_lines(&event, view_mode, prefs) {
                state.push_view_line(WorkflowViewLine {
                    indent: line.indent + state.active_transcript_indent,
                    ..line
                });
            }
        }
    }
}

fn drain_step_results_interactive(
    log: &Path,
    state: &mut WorkflowInteractiveState,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    let Ok(bytes) = std::fs::read(log) else {
        return;
    };
    let lines: Vec<&[u8]> = bytes
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();

    for line in lines.iter().skip(state.seen_step_results) {
        state.seen_step_results += 1;
        let Ok(rec): Result<StepResultRecord, _> = serde_json::from_slice(line) else {
            continue;
        };
        state.step_results.insert(rec.step_id.clone(), rec.clone());
        if rec.skipped {
            state.push_line(UiStatus::Skipped, format!("skipped  ·  {}", rec.step_id));
            continue;
        }
        append_step_result_lines(state, &rec, view_mode, prefs);
    }
}

fn append_step_result_lines(
    state: &mut WorkflowInteractiveState,
    rec: &StepResultRecord,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    // A `run:` step is fan-out iff it actually produced units (i.e. it
    // carried `for_each:`). Normalize it to one of the two rendering
    // shapes so the match below stays a pure shape dispatch.
    let render_kind = match rec.kind {
        StepKind::Run if !rec.items.is_empty() => StepKind::ForEach,
        StepKind::Run => StepKind::Linear,
        other => other,
    };
    match render_kind {
        StepKind::Linear
        | StepKind::Branch
        | StepKind::Split
        | StepKind::Join
        | StepKind::Loop
        | StepKind::Action
        | StepKind::ApprovalGate
        // I-39: an unrecognized future kind falls back to the generic
        // linear rendering, never a panic.
        | StepKind::Unknown
        // Never produced by the normalization above; listed so this match
        // stays exhaustive without a catch-all.
        | StepKind::Run => {
            let status = if rec.success {
                UiStatus::Complete
            } else {
                UiStatus::Failed
            };
            let closure = if rec.success {
                "step complete"
            } else {
                "step failed"
            };
            let detail = match state.step_tally(&rec.step_id) {
                Some(tally) => format!("{closure}  ·  {tally}"),
                None => closure.to_string(),
            };
            state.push_tree_item(
                status,
                0,
                retained_tree_item_text(status, &rec.step_id, &detail),
            );
            if !rec.output.trim().is_empty() {
                match view_mode {
                    LiveViewMode::Focused => {
                        let label = if rec.success { "output" } else { "error" };
                        state.push_tree_note(
                            if rec.success {
                                UiStatus::Active
                            } else {
                                UiStatus::Failed
                            },
                            1,
                            retained_tree_note_text(
                                if rec.success {
                                    UiStatus::Active
                                } else {
                                    UiStatus::Failed
                                },
                                &format!("{label}  {}", truncate_single_line(&rec.output, 96)),
                            ),
                        );
                    }
                    LiveViewMode::Compact => {}
                    LiveViewMode::Full => {
                        let payload = render_payload(&rec.output, prefs);
                        for line in retained_payload_lines(
                            &payload,
                            if rec.success {
                                UiStatus::Active
                            } else {
                                UiStatus::Failed
                            },
                            1,
                        ) {
                            state.push_view_line(line);
                        }
                    }
                }
            }
        }
        StepKind::ForEach | StepKind::Parallel | StepKind::Panel => {
            let status = if rec.success {
                UiStatus::Complete
            } else {
                UiStatus::Failed
            };
            let kind = match rec.kind {
                StepKind::ForEach => "for_each",
                StepKind::Parallel => "parallel",
                StepKind::Panel => "panel",
                StepKind::Run => "run",
                StepKind::Linear => unreachable!(),
                StepKind::Branch => unreachable!(),
                StepKind::Split => unreachable!(),
                StepKind::Join => unreachable!(),
                StepKind::Loop => unreachable!(),
                StepKind::Action => unreachable!(),
                StepKind::ApprovalGate => unreachable!(),
                // I-39: unreachable for the same reason as the arms above —
                // the outer match already narrowed `rec.kind` to
                // ForEach/Parallel/Panel.
                StepKind::Unknown => unreachable!(),
            };
            let mut detail = format!(
                "{}  ·  {} {}",
                kind,
                rec.items.len(),
                if rec.items.len() == 1 {
                    "item"
                } else {
                    "items"
                }
            );
            if let Some(tally) = state.step_tally(&rec.step_id) {
                detail.push_str("  ·  ");
                detail.push_str(&tally);
            }
            state.push_tree_item(
                status,
                0,
                retained_tree_item_text(status, &rec.step_id, &detail),
            );
            append_fanout_item_lines(state, rec, view_mode, prefs);
        }
    }
}

fn append_fanout_item_lines(
    state: &mut WorkflowInteractiveState,
    rec: &StepResultRecord,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) {
    for item in &rec.items {
        let events: Vec<TxEvent> =
            if !item.transcript_path.as_os_str().is_empty() && item.transcript_path.exists() {
                let mut tailer = TranscriptTailer::new(&item.transcript_path);
                tailer.drain()
            } else {
                Vec::new()
            };
        let summary = summarize_compact_child_events(&events);
        let headline = match rec.kind {
            StepKind::ForEach | StepKind::Run => {
                let label = item_input_label(&item.item);
                if label.is_empty() {
                    format!("iter[{}]", item.index + 1)
                } else {
                    format!("iter[{}] · {}", item.index + 1, label)
                }
            }
            StepKind::Parallel | StepKind::Panel => item.sub_id.clone(),
            StepKind::Linear => unreachable!(),
            StepKind::Branch => unreachable!(),
            StepKind::Split => unreachable!(),
            StepKind::Join => unreachable!(),
            StepKind::Loop => unreachable!(),
            StepKind::Action => unreachable!(),
            StepKind::ApprovalGate => unreachable!(),
            // I-39: unreachable — this fn (`append_fanout_item_lines`) is
            // only ever called from the ForEach/Parallel/Panel arm above.
            StepKind::Unknown => unreachable!(),
        };
        let status = if item.success {
            UiStatus::Complete
        } else {
            UiStatus::Failed
        };
        state.total_tokens += summary.total_tokens;
        let detail = compact_child_detail(
            status,
            &summary.provider,
            &summary.model,
            summary.duration_ms,
            summary.total_tokens,
            match rec.kind {
                StepKind::Panel => Some(
                    rec.findings
                        .iter()
                        .filter(|finding| finding.source == item.sub_id)
                        .count(),
                ),
                _ => None,
            },
        );
        state.push_tree_item(
            status,
            1,
            retained_tree_item_text(status, &headline, &detail),
        );
        if matches!(view_mode, LiveViewMode::Compact | LiveViewMode::Full) {
            for event in &events {
                for line in workflow_transcript_event_lines(event, view_mode, prefs) {
                    state.push_view_line(WorkflowViewLine {
                        indent: line.indent + 2,
                        ..line
                    });
                }
            }
        } else if !item.success {
            let reason = summary.error.as_deref().unwrap_or("item failed");
            state.push_tree_note(
                UiStatus::Failed,
                2,
                retained_tree_note_text(
                    UiStatus::Failed,
                    &format!("error  {}", truncate_single_line(reason, 88)),
                ),
            );
        } else if view_mode == LiveViewMode::Focused {
            if let Some(note) = compact_child_note(&summary) {
                state.push_tree_note(
                    UiStatus::Active,
                    2,
                    retained_tree_note_text(UiStatus::Active, &note),
                );
            }
        }
    }
}

fn workflow_transcript_event_lines(
    event: &TxEvent,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) -> Vec<WorkflowViewLine> {
    match event {
        TxEvent::RunStart {
            run_id,
            workspace_id,
            mode,
            started_at,
            ..
        } => {
            if !view_mode.shows_full_payloads() {
                return Vec::new();
            }
            vec![WorkflowViewLine {
                status: UiStatus::Active,
                text: retained_workflow_event_line(
                    UiStatus::Active,
                    "run started",
                    &format!(
                        "{}  ·  workspace {}  ·  mode {}  ·  {}",
                        compact_workflow_run_id(run_id),
                        workspace_id,
                        format!("{mode:?}").to_lowercase(),
                        started_at.format("%Y-%m-%d %H:%M:%S UTC")
                    ),
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::TurnStart { turn_idx } => {
            if !view_mode.shows_full_payloads() {
                return Vec::new();
            }
            vec![WorkflowViewLine {
                status: UiStatus::Working,
                text: retained_workflow_event_line(
                    UiStatus::Working,
                    &format!("turn {turn_idx}"),
                    "assistant turn started",
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::AssistantDelta { .. } => Vec::new(),
        TxEvent::AssistantMessage { content, thinking } => {
            let mut out = Vec::new();
            if view_mode.shows_full_payloads() {
                if let Some(thinking) = thinking.as_deref().filter(|value| !value.trim().is_empty())
                {
                    let payload = render_payload(thinking, prefs);
                    let mut lines = payload.rendered.lines();
                    if let Some(first) = lines.next() {
                        out.push(WorkflowViewLine {
                            status: UiStatus::Active,
                            text: retained_workflow_event_line_raw(UiStatus::Active, "thinking", first),
                            continuation: false,
                            indent: 0,
                            kind: WorkflowViewLineKind::Event,
                        });
                        for line in lines {
                            out.push(WorkflowViewLine {
                                status: UiStatus::Active,
                                text: line.to_string(),
                                continuation: true,
                                indent: 0,
                                kind: WorkflowViewLineKind::Event,
                            });
                        }
                    }
                }
            } else if let Some(thinking) =
                thinking.as_deref().filter(|value| !value.trim().is_empty())
            {
                out.push(WorkflowViewLine {
                    status: UiStatus::Active,
                    text: retained_workflow_event_line(
                        UiStatus::Active,
                        "thinking",
                        &truncate_single_line(thinking, 96),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                });
            }
            if !content.trim().is_empty() {
                match view_mode {
                    LiveViewMode::Focused => out.push(WorkflowViewLine {
                        status: UiStatus::Active,
                        text: retained_workflow_event_line(
                            UiStatus::Active,
                            "assistant output",
                            &truncate_single_line(content, 96),
                        ),
                        continuation: false,
                        indent: 0,
                        kind: WorkflowViewLineKind::Event,
                    }),
                    LiveViewMode::Compact | LiveViewMode::Full => {
                        let highlighted = render_assistant_content(content.trim(), prefs).rendered;
                        let mut lines = highlighted.split('\n');
                        if let Some(first) = lines.next() {
                            out.push(WorkflowViewLine {
                                status: UiStatus::Active,
                                text: retained_workflow_event_line_raw(
                                    UiStatus::Active,
                                    "assistant output",
                                    first,
                                ),
                                continuation: false,
                                indent: 0,
                                kind: WorkflowViewLineKind::Event,
                            });
                            for line in lines {
                                out.push(WorkflowViewLine {
                                    status: UiStatus::Active,
                                    text: line.to_string(),
                                    continuation: true,
                                    indent: 0,
                                    kind: WorkflowViewLineKind::Event,
                                });
                            }
                        }
                    }
                }
            }
            out
        }
        TxEvent::ToolCall { tool, input, .. } => match view_mode {
            LiveViewMode::Focused | LiveViewMode::Compact => vec![WorkflowViewLine {
                status: UiStatus::Working,
                text: retained_workflow_event_line(
                    UiStatus::Working,
                    &format!("tool {tool}"),
                    &summarize_tool_input(tool, input),
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }],
            LiveViewMode::Full => {
                let mut out = vec![WorkflowViewLine {
                    status: UiStatus::Working,
                    text: retained_workflow_event_line(
                        UiStatus::Working,
                        &format!("tool {tool}"),
                        &summarize_tool_input(tool, input),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                }];
                if let Some(rendered) = render_tool_input(tool, input, prefs) {
                    out.extend(rendered.lines().map(|line| WorkflowViewLine {
                        status: UiStatus::Working,
                        text: line.to_string(),
                        continuation: true,
                        indent: 1,
                        kind: WorkflowViewLineKind::Event,
                    }));
                }
                out
            }
        },
        TxEvent::ToolResult {
            output,
            error,
            duration_ms,
            ..
        } => {
            let status = if error.is_some() {
                UiStatus::Failed
            } else {
                UiStatus::Complete
            };
            let label = if error.is_some() {
                "tool error"
            } else {
                "tool result"
            };
            let raw = error.as_deref().unwrap_or(output.as_str());
            let payload = render_payload(raw, prefs);
            match view_mode {
                LiveViewMode::Focused => vec![WorkflowViewLine {
                    status,
                    text: retained_workflow_event_line(
                        status,
                        label,
                        &workflow_payload_summary(&payload, *duration_ms),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                }],
                LiveViewMode::Compact => {
                    let mut out = vec![WorkflowViewLine {
                        status,
                        text: retained_workflow_event_line(
                            status,
                            label,
                            &workflow_payload_summary(&payload, *duration_ms),
                        ),
                        continuation: false,
                        indent: 0,
                        kind: WorkflowViewLineKind::Event,
                    }];
                    out.extend(
                        render_payload_preview_lines(&payload, 5)
                            .into_iter()
                            .map(|line| WorkflowViewLine {
                                status,
                                text: line,
                                continuation: true,
                                indent: 1,
                                kind: WorkflowViewLineKind::Event,
                            }),
                    );
                    out
                }
                LiveViewMode::Full => {
                    let mut out = vec![WorkflowViewLine {
                        status,
                        text: retained_workflow_event_line(
                            status,
                            label,
                            &workflow_payload_summary(&payload, *duration_ms),
                        ),
                        continuation: false,
                        indent: 0,
                        kind: WorkflowViewLineKind::Event,
                    }];
                    out.extend(retained_payload_lines(&payload, status, 1));
                    out
                }
            }
        }
        TxEvent::FileEdit { path, kind, diff } => match view_mode {
            LiveViewMode::Focused => vec![WorkflowViewLine {
                status: UiStatus::Complete,
                text: retained_workflow_event_line(
                    UiStatus::Complete,
                    "file edit",
                    &format!("{} {}", format!("{kind:?}").to_lowercase(), path),
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }],
            LiveViewMode::Compact => {
                let payload = render_payload(diff, prefs);
                let mut out = vec![WorkflowViewLine {
                    status: UiStatus::Complete,
                    text: retained_workflow_event_line(
                        UiStatus::Complete,
                        "file edit",
                        &format!(
                            "{} {}  ·  {}",
                            format!("{kind:?}").to_lowercase(),
                            path,
                            payload.headline
                        ),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                }];
                out.extend(
                    render_payload_preview_lines(&payload, 8)
                        .into_iter()
                        .map(|line| WorkflowViewLine {
                            status: UiStatus::Complete,
                            text: line,
                            continuation: true,
                            indent: 1,
                            kind: WorkflowViewLineKind::Event,
                        }),
                );
                out
            }
            LiveViewMode::Full => {
                let payload = render_payload(diff, prefs);
                let mut out = vec![WorkflowViewLine {
                    status: UiStatus::Complete,
                    text: retained_workflow_event_line(
                        UiStatus::Complete,
                        "file edit",
                        &format!(
                            "{} {}  ·  {}",
                            format!("{kind:?}").to_lowercase(),
                            path,
                            payload.headline
                        ),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                }];
                out.extend(retained_payload_lines(&payload, UiStatus::Complete, 1));
                out
            }
        },
        TxEvent::CommandRun {
            argv,
            cwd,
            exit_code,
            ..
        } => vec![WorkflowViewLine {
            status: if *exit_code == 0 {
                UiStatus::Complete
            } else {
                UiStatus::Failed
            },
            text: retained_workflow_event_line(
                if *exit_code == 0 {
                    UiStatus::Complete
                } else {
                    UiStatus::Failed
                },
                "command",
                &format!(
                    "{}  ·  cwd {}  ·  exit {}",
                    truncate_single_line(&argv.join(" "), 64),
                    truncate_single_line(cwd, 24),
                    exit_code
                ),
            ),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::ActionEmitted {
            kind,
            allowed,
            applied,
            reason,
            ..
        } => {
            let status = if *applied {
                UiStatus::Complete
            } else if *allowed {
                UiStatus::Awaiting
            } else {
                UiStatus::Failed
            };
            let mut detail = format!("{kind}  ·  allowed={allowed} applied={applied}");
            if let Some(reason) = reason.as_deref().filter(|value| !value.trim().is_empty()) {
                detail.push_str("  ·  ");
                detail.push_str(&truncate_single_line(reason, 64));
            }
            vec![WorkflowViewLine {
                status,
                text: retained_workflow_event_line_raw(status, "action", &detail),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::ToolAudit {
            tool,
            declared,
            granted,
            blocked,
            decision,
            ..
        } => {
            // Every call is audited; only a denial or an ungranted `actions:`
            // entry adds anything to the call's own row.
            if !rupu_transcript::grant::tool_audit_notable(*blocked, *declared, *granted) {
                return Vec::new();
            }
            let status = if *blocked {
                UiStatus::Failed
            } else {
                UiStatus::Complete
            };
            let detail = rupu_transcript::grant::tool_audit_detail(
                tool,
                *declared,
                *granted,
                *blocked,
                decision.as_deref(),
            );
            vec![WorkflowViewLine {
                status,
                text: retained_workflow_event_line_raw(status, "tool audit", &detail),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::GateRequested {
            gate_id,
            prompt,
            decision,
            decided_by,
        } => {
            let mut detail = format!("{gate_id}  ·  {}", truncate_single_line(prompt, 72));
            if let Some(decision) = decision.as_deref() {
                detail.push_str(&format!("  ·  decision {decision}"));
            }
            if let Some(decided_by) = decided_by.as_deref() {
                detail.push_str(&format!("  ·  by {decided_by}"));
            }
            vec![WorkflowViewLine {
                status: UiStatus::Awaiting,
                text: retained_workflow_event_line_raw(
                    UiStatus::Awaiting,
                    "approval gate",
                    &detail,
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::TurnEnd {
            turn_idx,
            tokens_in,
            tokens_out,
            ..
        } => {
            if !view_mode.shows_full_payloads() {
                return Vec::new();
            }
            vec![WorkflowViewLine {
                status: UiStatus::Complete,
                text: retained_workflow_event_line(
                    UiStatus::Complete,
                    "turn complete",
                    &format!(
                        "turn {turn_idx}  ·  in {} out {}",
                        tokens_in.unwrap_or(0),
                        tokens_out.unwrap_or(0)
                    ),
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::Usage {
            provider,
            model,
            input_tokens,
            output_tokens,
            cached_tokens,
            ..
        } => {
            if !view_mode.shows_full_payloads() {
                return Vec::new();
            }
            vec![WorkflowViewLine {
                status: UiStatus::Active,
                text: retained_workflow_event_line_raw(
                    UiStatus::Active,
                    "usage",
                    &format!(
                        "{provider} · {model}  ·  in {input_tokens} out {output_tokens} cached {cached_tokens}"
                    ),
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::RunComplete {
            status,
            total_tokens,
            duration_ms,
            error,
            ..
        } => {
            let ui_status = match status {
                rupu_transcript::RunStatus::Ok => UiStatus::Complete,
                rupu_transcript::RunStatus::Error | rupu_transcript::RunStatus::Aborted => {
                    UiStatus::Failed
                }
            };
            let mut detail = format!(
                "status {}  ·  {}ms  ·  {} tokens",
                format!("{status:?}").to_lowercase(),
                duration_ms,
                total_tokens
            );
            if let Some(error) = error.as_deref().filter(|value| !value.trim().is_empty()) {
                detail.push_str("  ·  ");
                detail.push_str(&truncate_single_line(error, 72));
            }
            vec![WorkflowViewLine {
                status: ui_status,
                text: retained_workflow_event_line_raw(ui_status, "run complete", &detail),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::Thinking { text, provider, .. } => {
            match text.as_deref().filter(|t| !t.trim().is_empty()) {
                None => vec![WorkflowViewLine {
                    status: UiStatus::Active,
                    text: retained_workflow_event_line(
                        UiStatus::Active,
                        "thinking",
                        &format!("[redacted reasoning · {provider}]"),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                }],
                Some(t) if view_mode.shows_full_payloads() => {
                    let payload = render_payload(t, prefs);
                    let mut lines = payload.rendered.lines();
                    let mut out = Vec::new();
                    if let Some(first) = lines.next() {
                        out.push(WorkflowViewLine {
                            status: UiStatus::Active,
                            text: retained_workflow_event_line_raw(UiStatus::Active, "thinking", first),
                            continuation: false,
                            indent: 0,
                            kind: WorkflowViewLineKind::Event,
                        });
                        for line in lines {
                            out.push(WorkflowViewLine {
                                status: UiStatus::Active,
                                text: line.to_string(),
                                continuation: true,
                                indent: 0,
                                kind: WorkflowViewLineKind::Event,
                            });
                        }
                    }
                    out
                }
                Some(t) => vec![WorkflowViewLine {
                    status: UiStatus::Active,
                    text: retained_workflow_event_line(
                        UiStatus::Active,
                        "thinking",
                        &truncate_single_line(t, 96),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                }],
            }
        }
        TxEvent::ThinkingDelta { .. } => Vec::new(),
        TxEvent::UserMessage { content } => {
            if !view_mode.shows_full_payloads() {
                vec![WorkflowViewLine {
                    status: UiStatus::Active,
                    text: retained_workflow_event_line(
                        UiStatus::Active,
                        "prompt",
                        &truncate_single_line(content, 96),
                    ),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                }]
            } else {
                let payload = render_payload(content, prefs);
                let mut lines = payload.rendered.lines();
                let mut out = Vec::new();
                if let Some(first) = lines.next() {
                    out.push(WorkflowViewLine {
                        status: UiStatus::Active,
                        text: retained_workflow_event_line_raw(UiStatus::Active, "prompt", first),
                        continuation: false,
                        indent: 0,
                        kind: WorkflowViewLineKind::Event,
                    });
                    for line in lines {
                        out.push(WorkflowViewLine {
                            status: UiStatus::Active,
                            text: line.to_string(),
                            continuation: true,
                            indent: 0,
                            kind: WorkflowViewLineKind::Event,
                        });
                    }
                }
                out
            }
        }
        TxEvent::Seed {
            message_count,
            source_transcript,
            ..
        } => {
            let detail = match source_transcript {
                Some(src) => format!(
                    "{message_count} prior messages seed this run  ·  from {}",
                    truncate_single_line(src, 48)
                ),
                None => format!("{message_count} prior messages seed this run"),
            };
            vec![WorkflowViewLine {
                status: UiStatus::Active,
                text: retained_workflow_event_line(UiStatus::Active, "seed", &detail),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::Notice { kind, message } => vec![WorkflowViewLine {
            status: UiStatus::Awaiting,
            text: retained_workflow_event_line(
                UiStatus::Awaiting,
                "notice",
                &format!("{kind}  ·  {}", truncate_single_line(message, 96)),
            ),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::ToolGrant {
            entries,
            narrowed,
            unavailable,
            ..
        } => vec![WorkflowViewLine {
            status: UiStatus::Active,
            text: retained_workflow_event_line(
                UiStatus::Active,
                "tools",
                &rupu_transcript::grant::tool_grant_line(entries, narrowed, unavailable),
            ),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::SkillIndex { skills } => vec![WorkflowViewLine {
            status: UiStatus::Active,
            text: retained_workflow_event_line(
                UiStatus::Active,
                "skills",
                &rupu_transcript::skills::skill_index_line(skills),
            ),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::Message {
            direction,
            kind,
            from,
            to,
            body,
            ..
        } => vec![WorkflowViewLine {
            status: UiStatus::Active,
            text: retained_workflow_event_line(UiStatus::Active, "message", &rupu_transcript::messages::message_line(*direction, kind, from, to.as_deref(), body)),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::Injected {
            source,
            cadence,
            content,
            ..
        } => vec![WorkflowViewLine {
            status: UiStatus::Active,
            text: retained_workflow_event_line(UiStatus::Active, "injected", &rupu_transcript::messages::injected_line(source, cadence, content)),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::SkillLoad {
            name,
            content_hash,
            via,
            ..
        } => vec![WorkflowViewLine {
            status: UiStatus::Active,
            text: retained_workflow_event_line(
                UiStatus::Active,
                "skills",
                &rupu_transcript::skills::skill_load_line(name, via, content_hash),
            ),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::Compaction {
            seq,
            summarized_messages,
            backup_path,
            ..
        } => vec![WorkflowViewLine {
            status: UiStatus::Active,
            text: retained_workflow_event_line(
                UiStatus::Active,
                "compaction",
                &format!(
                    "seq {seq}  ·  summarized {summarized_messages} messages  ·  backup {backup_path}"
                ),
            ),
            continuation: false,
            indent: 0,
            kind: WorkflowViewLineKind::Event,
        }],
        TxEvent::NetFlow { flow } => {
            let ok = flow.status.is_some_and(|s| s < 400) && flow.error.is_none();
            let status = if ok {
                UiStatus::Complete
            } else {
                UiStatus::Failed
            };
            vec![WorkflowViewLine {
                status,
                text: retained_workflow_event_line_raw(
                    status,
                    "net flow",
                    &format!(
                        "{} {}{}  ·  {}  ·  {}ms",
                        flow.method,
                        flow.host,
                        flow.path,
                        flow.status.map(|s| s.to_string()).unwrap_or_else(|| "-".into()),
                        flow.duration_ms.unwrap_or(0),
                    ),
                ),
                continuation: false,
                indent: 0,
                kind: WorkflowViewLineKind::Event,
            }]
        }
        TxEvent::Outcome { .. } | TxEvent::Recovery { .. } | TxEvent::AssistantBlock { .. } | TxEvent::ToolApproval { .. } | TxEvent::Unknown { .. } => {
            super::outcome_row::outcome_event_row(event)
                .into_iter()
                .map(|(status, label, text)| WorkflowViewLine {
                    status,
                    text: retained_workflow_event_line_raw(status, label, &text),
                    continuation: false,
                    indent: 0,
                    kind: WorkflowViewLineKind::Event,
                })
                .collect()
        }
    }
}

fn retained_dispatch_child_lines(
    headline: &str,
    output: &str,
    fallback_error: Option<&str>,
    prefs: &UiPrefs,
    view_mode: LiveViewMode,
    indent: usize,
) -> Vec<WorkflowViewLine> {
    let parsed: serde_json::Value = match serde_json::from_str(output) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    retained_dispatch_outcome_lines(headline, &parsed, fallback_error, prefs, view_mode, indent)
}

fn retained_dispatch_children_lines(
    output: &str,
    prefs: &UiPrefs,
    view_mode: LiveViewMode,
    indent: usize,
) -> Vec<WorkflowViewLine> {
    let parsed: serde_json::Value = match serde_json::from_str(output) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let Some(results) = parsed.get("results").and_then(|value| value.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, outcome) in results {
        out.extend(retained_dispatch_outcome_lines(
            id, outcome, None, prefs, view_mode, indent,
        ));
    }
    out
}

fn retained_dispatch_outcome_lines(
    headline: &str,
    outcome: &serde_json::Value,
    fallback_error: Option<&str>,
    prefs: &UiPrefs,
    view_mode: LiveViewMode,
    indent: usize,
) -> Vec<WorkflowViewLine> {
    let transcript_path = outcome["transcript_path"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_default();
    let tokens_used = outcome["tokens_used"].as_u64().unwrap_or(0);
    let duration_ms = outcome["duration_ms"].as_u64().unwrap_or(0);
    let success = outcome["ok"].as_bool().unwrap_or(true);
    let dispatch_error = outcome["error"].as_str().or(fallback_error);
    let events: Vec<TxEvent> =
        if !transcript_path.as_os_str().is_empty() && transcript_path.exists() {
            TranscriptTailer::new(&transcript_path).drain()
        } else {
            Vec::new()
        };
    let summary = summarize_compact_child_events(&events);
    let status = if success {
        UiStatus::Complete
    } else {
        UiStatus::Failed
    };
    let detail = compact_child_detail(
        status,
        &summary.provider,
        &summary.model,
        if summary.duration_ms > 0 {
            summary.duration_ms
        } else {
            duration_ms
        },
        if summary.total_tokens > 0 {
            summary.total_tokens
        } else {
            tokens_used
        },
        None,
    );
    let mut out = vec![WorkflowViewLine {
        status,
        text: retained_tree_item_text(status, headline, &detail),
        continuation: false,
        indent,
        kind: WorkflowViewLineKind::TreeItem,
    }];
    match view_mode {
        LiveViewMode::Compact | LiveViewMode::Full => {
            for event in &events {
                for line in workflow_transcript_event_lines(event, view_mode, prefs) {
                    out.push(WorkflowViewLine {
                        indent: line.indent + indent + 1,
                        ..line
                    });
                }
            }
        }
        LiveViewMode::Focused => {
            if !success {
                out.push(WorkflowViewLine {
                    status: UiStatus::Failed,
                    text: retained_tree_note_text(
                        UiStatus::Failed,
                        &format!(
                            "error  {}",
                            truncate_single_line(dispatch_error.unwrap_or("dispatch failed"), 96)
                        ),
                    ),
                    continuation: false,
                    indent: indent + 1,
                    kind: WorkflowViewLineKind::TreeNote,
                });
            } else if let Some(note) = compact_child_note(&summary) {
                out.push(WorkflowViewLine {
                    status: UiStatus::Active,
                    text: retained_tree_note_text(UiStatus::Active, &note),
                    continuation: false,
                    indent: indent + 1,
                    kind: WorkflowViewLineKind::TreeNote,
                });
            }
        }
    }
    if !success && events.is_empty() && !matches!(view_mode, LiveViewMode::Focused) {
        out.push(WorkflowViewLine {
            status: UiStatus::Failed,
            text: retained_tree_note_text(
                UiStatus::Failed,
                &truncate_single_line(dispatch_error.unwrap_or("dispatch failed"), 96),
            ),
            continuation: false,
            indent: indent + 1,
            kind: WorkflowViewLineKind::TreeNote,
        });
    }
    out
}

fn workflow_payload_summary(payload: &RenderedPayload, duration_ms: u64) -> String {
    let detail = truncate_single_line(&payload.headline, 90);
    if duration_ms > 0 {
        format!("{detail}  ·  {duration_ms}ms")
    } else {
        detail
    }
}

fn retained_tree_item_text(status: UiStatus, label: &str, detail: &str) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, status.color());
    if !detail.trim().is_empty() {
        let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
        let _ = palette::write_colored(&mut buf, detail, DIM);
    }
    buf
}

fn retained_tree_note_text(status: UiStatus, message: &str) -> String {
    let mut buf = String::new();
    let _ = palette::write_colored(&mut buf, message, status.color());
    buf
}

fn retained_payload_lines(
    payload: &RenderedPayload,
    status: UiStatus,
    indent: usize,
) -> Vec<WorkflowViewLine> {
    payload
        .rendered
        .lines()
        .map(|line| WorkflowViewLine {
            status,
            text: line.to_string(),
            continuation: true,
            indent,
            kind: WorkflowViewLineKind::Event,
        })
        .collect()
}

enum WorkflowNavAction {
    Handled,
    ToggleView,
    Cancel,
}

fn handle_workflow_navigation_keypress(
    record: &RunRecord,
    state: &mut WorkflowInteractiveState,
    key: crossterm::event::KeyEvent,
) -> Option<WorkflowNavAction> {
    match (key.code, key.modifiers) {
        (KeyCode::Char('f'), _) => Some(WorkflowNavAction::ToggleView),
        (KeyCode::Up, _) | (KeyCode::Char('k'), _) => {
            state.viewport.scroll_up(1);
            Some(WorkflowNavAction::Handled)
        }
        (KeyCode::Down, _) | (KeyCode::Char('j'), _) => {
            state.viewport.scroll_down(1);
            Some(WorkflowNavAction::Handled)
        }
        (KeyCode::PageUp, _) => {
            state.viewport.page_up();
            Some(WorkflowNavAction::Handled)
        }
        (KeyCode::PageDown, _) => {
            state.viewport.page_down();
            Some(WorkflowNavAction::Handled)
        }
        (KeyCode::Char('g'), KeyModifiers::NONE) => {
            state.viewport.jump_top();
            Some(WorkflowNavAction::Handled)
        }
        (KeyCode::Char('G'), _) | (KeyCode::End, _) => {
            state.viewport.jump_bottom();
            Some(WorkflowNavAction::Handled)
        }
        (KeyCode::Char('?'), _) => {
            state.push_line(
                UiStatus::Active,
                "help  ·  f cycle view  ·  ↑/↓ scroll  ·  PgUp/PgDn page  ·  g top  ·  G tail  ·  x cancel",
            );
            Some(WorkflowNavAction::Handled)
        }
        (KeyCode::Char('x'), _)
            if matches!(
                record.status,
                rupu_orchestrator::RunStatus::Pending | rupu_orchestrator::RunStatus::Running
            ) =>
        {
            Some(WorkflowNavAction::Cancel)
        }
        (KeyCode::Char('q'), _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
            if record.status != rupu_orchestrator::RunStatus::AwaitingApproval =>
        {
            state.push_line(
                UiStatus::Awaiting,
                format!(
                    "workflow stays attached until completion  ·  current step {}",
                    record.active_step_id.as_deref().unwrap_or("pending")
                ),
            );
            Some(WorkflowNavAction::Handled)
        }
        _ => None,
    }
}

fn workflow_status_ui(record: &RunRecord) -> UiStatus {
    match record.status {
        rupu_orchestrator::RunStatus::Pending => UiStatus::Waiting,
        rupu_orchestrator::RunStatus::Running => UiStatus::Working,
        rupu_orchestrator::RunStatus::AwaitingApproval => UiStatus::Awaiting,
        rupu_orchestrator::RunStatus::Completed => UiStatus::Complete,
        rupu_orchestrator::RunStatus::Failed
        | rupu_orchestrator::RunStatus::Rejected
        | rupu_orchestrator::RunStatus::Cancelled => UiStatus::Failed,
        // No dedicated "paused" glyph yet; reuse `Awaiting`'s pause glyph
        // (`⏸`) as the closest visual match until a dedicated status lands.
        rupu_orchestrator::RunStatus::Paused => UiStatus::Awaiting,
    }
}

fn retained_workflow_ui_prefs() -> anyhow::Result<UiPrefs> {
    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    // UI prefs only — lock does not apply (I-7)
    let cfg = paths::load_config_for_display(&global, project_root.as_deref(), &pwd, false);
    Ok(UiPrefs::resolve(&cfg.ui, false, None, None, None))
}

fn handle_workflow_approval_keypress(
    run_id: &str,
    record: &RunRecord,
    step_results_log: &Path,
    run_store: &rupu_orchestrator::RunStore,
    state: &mut WorkflowInteractiveState,
    key: crossterm::event::KeyEvent,
) -> io::Result<Option<AttachOutcome>> {
    let step_id = record
        .awaiting_step_id
        .clone()
        .unwrap_or_else(|| "approval_gate".to_string());
    match (key.code, key.modifiers) {
        (KeyCode::Char('v'), _) | (KeyCode::Char('V'), _) => {
            append_findings_lines(state, &load_findings_groups(step_results_log, &step_id));
            Ok(None)
        }
        (KeyCode::Char('a'), _) | (KeyCode::Char('A'), _) => {
            let approver = whoami::username();
            // The gate this view shows; any other parked gate stays parked
            // (spec §7).
            match run_store.approve_gate(
                run_id,
                &approver,
                chrono::Utc::now(),
                record.awaiting_step_id.as_deref(),
            ) {
                Ok(_) => Ok(Some(AttachOutcome::Approved {
                    awaited_step_id: step_id,
                })),
                Err(e) => lost_to_decision_elsewhere(run_id, record, run_store, e),
            }
        }
        (KeyCode::Char('r'), _) | (KeyCode::Char('R'), _) => {
            let approver = whoami::username();
            match run_store.reject_gate(
                run_id,
                &approver,
                "rejected by operator",
                chrono::Utc::now(),
                record.awaiting_step_id.as_deref(),
            ) {
                Ok(_) => Ok(Some(AttachOutcome::Rejected)),
                Err(e) => lost_to_decision_elsewhere(run_id, record, run_store, e),
            }
        }
        (KeyCode::Char('q'), _)
        | (KeyCode::Esc, _)
        | (KeyCode::Char('c'), KeyModifiers::CONTROL) => Ok(Some(AttachOutcome::Detached)),
        _ => Ok(None),
    }
}

/// The store refused the retained view's `a` / `r`. When the gate is no
/// longer parked — decided in another process first, or the run ended —
/// the key is dropped (the first decision stands; the view's next poll says
/// what became of the gate and follows the run). Anything else fails the
/// view, as before.
fn lost_to_decision_elsewhere(
    run_id: &str,
    record: &RunRecord,
    run_store: &rupu_orchestrator::RunStore,
    e: rupu_orchestrator::ApprovalError,
) -> io::Result<Option<AttachOutcome>> {
    match run_store.load(run_id) {
        Ok(now) if !gate_still_parked(&now, record.awaiting_step_id.as_deref()) => Ok(None),
        _ => Err(io::Error::other(e.to_string())),
    }
}

fn append_findings_lines(
    state: &mut WorkflowInteractiveState,
    groups: &[(String, Vec<FindingRecord>)],
) {
    let total: usize = groups.iter().map(|(_, findings)| findings.len()).sum();
    if total == 0 {
        state.push_line(UiStatus::Skipped, "(no findings)");
        return;
    }
    state.push_line(
        UiStatus::Awaiting,
        if total == 1 {
            "1 finding".to_string()
        } else {
            format!("{total} findings")
        },
    );
    for (step_id, findings) in groups {
        if groups.len() > 1 && !step_id.is_empty() {
            state.push_line(
                UiStatus::Active,
                format!("from {step_id} ({})", findings.len()),
            );
        }
        for finding in findings {
            state.push_line(
                UiStatus::Failed,
                format!(
                    "[{}] {}",
                    finding.severity,
                    truncate_single_line(&finding.title, 88)
                ),
            );
            if !finding.source.is_empty() {
                state.push_line(UiStatus::Active, format!("  source  {}", finding.source));
            }
            if !finding.body.is_empty() {
                state.push_line(
                    UiStatus::Active,
                    format!("  {}", truncate_single_line(&finding.body, 96)),
                );
            }
        }
    }
}

fn build_workflow_screen_rows(
    workflow_name: &str,
    record: &RunRecord,
    state: &mut WorkflowInteractiveState,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) -> Vec<String> {
    let (width, height) = terminal::size().unwrap_or((100, 30));
    let width = width.max(40) as usize;
    let height = height.max(12) as usize;
    build_workflow_screen_rows_for_size(
        workflow_name,
        record,
        state,
        view_mode,
        prefs,
        width,
        height,
    )
}

fn build_workflow_screen_rows_for_size(
    workflow_name: &str,
    record: &RunRecord,
    state: &mut WorkflowInteractiveState,
    view_mode: LiveViewMode,
    _prefs: &UiPrefs,
    width: usize,
    height: usize,
) -> Vec<String> {
    let mut rows = vec![
        render_workflow_header_line(workflow_name, record, view_mode, width),
        String::new(),
        retained_workflow_kv_row(
            "status",
            record.status.as_str(),
            width,
            workflow_status_ui(record),
        ),
    ];
    if let Some(issue_ref) = record.issue_ref.as_deref() {
        rows.push(retained_workflow_kv_row(
            "issue",
            issue_ref,
            width,
            UiStatus::Active,
        ));
    }
    rows.push(retained_workflow_kv_row(
        "workspace",
        &format!(
            "{}  ·  {}",
            record.workspace_id,
            record.workspace_path.display()
        ),
        width,
        UiStatus::Active,
    ));
    let mut route = Vec::new();
    if let Some(backend) = record.backend_id.as_deref() {
        route.push(format!("backend {backend}"));
    }
    if let Some(worker) = record.worker_id.as_deref() {
        route.push(format!("worker {worker}"));
    }
    if !route.is_empty() {
        rows.push(retained_workflow_kv_row(
            "route",
            &route.join("  ·  "),
            width,
            UiStatus::Active,
        ));
    }
    if let Some(step_id) = record.active_step_id.as_deref() {
        let detail = if let Some(agent) = record.active_step_agent.as_deref() {
            format!("{step_id}  ·  {agent}")
        } else {
            step_id.to_string()
        };
        rows.push(retained_workflow_kv_row(
            "step",
            &detail,
            width,
            UiStatus::Working,
        ));
    }
    rows.push(String::new());

    let footer_reserved = 2usize;
    let available_event_rows = height
        .saturating_sub(rows.len())
        .saturating_sub(footer_reserved)
        .max(1);
    let event_rows = render_workflow_event_rows(state, width, available_event_rows);
    rows.extend(event_rows);
    while rows.len() < height.saturating_sub(footer_reserved) {
        rows.push(String::new());
    }

    rows.push(render_workflow_controls_line(record.status, width));
    rows.push(render_workflow_status_line(record, state, view_mode, width));
    rows.truncate(height);
    rows
}

pub(crate) fn render_workflow_snapshot_body(
    workflow_name: &str,
    record: &RunRecord,
    step_results_log: &Path,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
    width: usize,
) -> String {
    let mut state =
        rebuild_workflow_interactive_state(record, step_results_log, 0, view_mode, prefs, None);
    build_workflow_snapshot_rows_for_size(workflow_name, record, &mut state, view_mode, width)
        .join("\n")
}

fn build_workflow_snapshot_rows_for_size(
    workflow_name: &str,
    record: &RunRecord,
    state: &mut WorkflowInteractiveState,
    view_mode: LiveViewMode,
    width: usize,
) -> Vec<String> {
    let mut rows = vec![
        render_workflow_header_line(workflow_name, record, view_mode, width),
        String::new(),
        retained_workflow_kv_row(
            "status",
            record.status.as_str(),
            width,
            workflow_status_ui(record),
        ),
        retained_workflow_kv_row(
            "started",
            &record
                .started_at
                .format("%Y-%m-%d %H:%M:%S UTC")
                .to_string(),
            width,
            UiStatus::Active,
        ),
    ];
    if let Some(finished_at) = record.finished_at {
        rows.push(retained_workflow_kv_row(
            "finished",
            &finished_at.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
            width,
            UiStatus::Complete,
        ));
    }
    if let Some(issue_ref) = record.issue_ref.as_deref() {
        rows.push(retained_workflow_kv_row(
            "issue",
            issue_ref,
            width,
            UiStatus::Active,
        ));
    }
    rows.push(retained_workflow_kv_row(
        "workspace",
        &format!(
            "{}  ·  {}",
            record.workspace_id,
            record.workspace_path.display()
        ),
        width,
        UiStatus::Active,
    ));
    let mut route = Vec::new();
    if let Some(backend) = record.backend_id.as_deref() {
        route.push(format!("backend {backend}"));
    }
    if let Some(worker) = record.worker_id.as_deref() {
        route.push(format!("worker {worker}"));
    }
    if !route.is_empty() {
        rows.push(retained_workflow_kv_row(
            "route",
            &route.join("  ·  "),
            width,
            UiStatus::Active,
        ));
    }
    if let Some(step_id) = record.active_step_id.as_deref() {
        let detail = if let Some(agent) = record.active_step_agent.as_deref() {
            format!("{step_id}  ·  {agent}")
        } else {
            step_id.to_string()
        };
        rows.push(retained_workflow_kv_row(
            "step",
            &detail,
            width,
            UiStatus::Working,
        ));
    }
    if let Some(step_id) = record.awaiting_step_id.as_deref() {
        let mut detail = step_id.to_string();
        if let Some(since) = record.awaiting_since {
            detail.push_str(&format!(
                "  ·  since {}",
                since.format("%Y-%m-%d %H:%M:%S UTC")
            ));
        }
        if let Some(expires) = record.expires_at {
            detail.push_str(&format!(
                "  ·  expires {}",
                expires.format("%Y-%m-%d %H:%M:%S UTC")
            ));
        }
        rows.push(retained_workflow_kv_row(
            "awaiting",
            &detail,
            width,
            UiStatus::Awaiting,
        ));
    }
    if let Some(error) = record.error_message.as_deref() {
        rows.push(retained_workflow_kv_row(
            "error",
            error,
            width,
            UiStatus::Failed,
        ));
    }
    if matches!(view_mode, LiveViewMode::Compact | LiveViewMode::Full) && !record.inputs.is_empty()
    {
        rows.push(String::new());
        rows.push(render_workflow_snapshot_section_header(
            "inputs",
            "runtime inputs",
            width,
        ));
        rows.extend(render_workflow_snapshot_inputs_table(record, width));
    }
    rows.push(String::new());
    rows.extend(render_all_workflow_event_rows(state, width));
    rows.push(String::new());
    rows.push(render_workflow_snapshot_status_line(
        record, state, view_mode, width,
    ));
    rows
}

fn render_workflow_snapshot_section_header(label: &str, detail: &str, width: usize) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, BRAND);
    if !detail.is_empty() {
        let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
        let _ = palette::write_colored(&mut buf, detail, DIM);
    }
    truncate_workflow_ansi_line(&buf, width)
}

fn render_workflow_snapshot_inputs_table(record: &RunRecord, width: usize) -> Vec<String> {
    let mut table = crate::output::tables::new_table();
    table.set_header(vec!["KEY", "VALUE"]);
    for (key, value) in &record.inputs {
        table.add_row(vec![
            comfy_table::Cell::new(key),
            comfy_table::Cell::new(truncate_single_line(value, 72)),
        ]);
    }
    table
        .to_string()
        .lines()
        .map(|line| truncate_workflow_ansi_line(line, width))
        .collect()
}

fn render_workflow_controls_line(status: rupu_orchestrator::RunStatus, width: usize) -> String {
    let line = match status {
        rupu_orchestrator::RunStatus::AwaitingApproval => {
            "f cycle view  ·  ↑/↓ scroll  ·  PgUp/PgDn page  ·  g top  ·  G tail  ·  a approve  ·  r reject  ·  v findings  ·  q detach"
        }
        _ => "f cycle view  ·  ↑/↓ scroll  ·  PgUp/PgDn page  ·  g top  ·  G tail  ·  x cancel  ·  resize reflows automatically  ·  ? help",
    };
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, "controls", BRAND);
    let _ = palette::write_colored(&mut buf, &format!("  {line}"), DIM);
    truncate_workflow_ansi_line(&buf, width)
}

fn render_workflow_status_line(
    record: &RunRecord,
    state: &WorkflowInteractiveState,
    view_mode: LiveViewMode,
    width: usize,
) -> String {
    let text = match record.status {
        rupu_orchestrator::RunStatus::AwaitingApproval => format!(
            "view {}  ·  {}  ·  awaiting {}  ·  {}",
            view_mode.as_str(),
            state.viewport.status_text(),
            record.awaiting_step_id.as_deref().unwrap_or("approval"),
            truncate_single_line(
                record
                    .approval_prompt
                    .as_deref()
                    .unwrap_or("Approve this step?"),
                56
            )
        ),
        _ => format!(
            "view {}  ·  {}  ·  status {}  ·  current {}",
            view_mode.as_str(),
            state.viewport.status_text(),
            record.status.as_str(),
            record
                .active_step_id
                .as_deref()
                .unwrap_or(record.status.as_str())
        ),
    };
    retained_workflow_kv_row("view", &text, width, workflow_status_ui(record))
}

fn render_workflow_snapshot_status_line(
    record: &RunRecord,
    state: &WorkflowInteractiveState,
    view_mode: LiveViewMode,
    width: usize,
) -> String {
    let text = match record.status {
        rupu_orchestrator::RunStatus::AwaitingApproval => format!(
            "view {}  ·  static snapshot  ·  awaiting {}  ·  {}",
            view_mode.as_str(),
            record.awaiting_step_id.as_deref().unwrap_or("approval"),
            truncate_single_line(
                record
                    .approval_prompt
                    .as_deref()
                    .unwrap_or("Approve this step?"),
                56
            )
        ),
        _ => format!(
            "view {}  ·  static snapshot  ·  status {}  ·  total tokens {}",
            view_mode.as_str(),
            record.status.as_str(),
            state.total_tokens
        ),
    };
    retained_workflow_kv_row("view", &text, width, workflow_status_ui(record))
}

fn render_workflow_event_rows(
    state: &mut WorkflowInteractiveState,
    width: usize,
    max_rows: usize,
) -> Vec<String> {
    let mut line_counts = Vec::with_capacity(state.lines.len());
    let mut total_rows = 0usize;
    for index in 0..state.lines.len() {
        let count = state.render_cached_line_rows(index, width).len();
        line_counts.push(count);
        total_rows += count;
    }

    let bounds = state.viewport.window(total_rows, max_rows);
    let mut rows = Vec::with_capacity(max_rows.min(total_rows));
    let mut cursor = 0usize;
    for (index, count) in line_counts.into_iter().enumerate() {
        let next_cursor = cursor + count;
        if next_cursor <= bounds.start {
            cursor = next_cursor;
            continue;
        }
        if cursor >= bounds.end {
            break;
        }
        let rendered = state.render_cached_line_rows(index, width);
        let slice_start = bounds.start.saturating_sub(cursor).min(rendered.len());
        let slice_end = bounds.end.saturating_sub(cursor).min(rendered.len());
        rows.extend(rendered[slice_start..slice_end].iter().cloned());
        cursor = next_cursor;
    }
    rows
}

fn render_all_workflow_event_rows(state: &WorkflowInteractiveState, width: usize) -> Vec<String> {
    let mut rendered = Vec::new();
    for line in &state.lines {
        rendered.extend(render_workflow_view_line_rows(line, width));
    }
    rendered
}

fn render_workflow_view_line_rows(line: &WorkflowViewLine, width: usize) -> Vec<String> {
    let prefix = retained_workflow_line_prefix(line);
    let content_width = width.saturating_sub(visible_len(&prefix)).max(1);
    let mut rendered = Vec::new();
    for (idx, segment) in wrap_with_ansi(&line.text, content_width)
        .into_iter()
        .enumerate()
    {
        if idx == 0 && !line.continuation {
            rendered.push(format!("{prefix}{segment}"));
        } else {
            rendered.push(format!(
                "{}{}",
                retained_workflow_continuation_prefix(line),
                segment
            ));
        }
    }
    rendered
}

fn retained_workflow_line_prefix(line: &WorkflowViewLine) -> String {
    let mut value = workflow_rail_prefix(line.indent);
    match line.kind {
        WorkflowViewLineKind::Event => {
            if line.indent > 0 {
                let _ = palette::write_colored(&mut value, "├─ ", BRAND);
                let _ = palette::write_bold_colored(
                    &mut value,
                    &line.status.glyph().to_string(),
                    line.status.color(),
                );
                value.push(' ');
            } else {
                let _ = palette::write_bold_colored(
                    &mut value,
                    &line.status.glyph().to_string(),
                    line.status.color(),
                );
                value.push(' ');
            }
        }
        WorkflowViewLineKind::TreeItem => {
            let _ = palette::write_colored(&mut value, "├─ ", BRAND);
            let _ = palette::write_bold_colored(
                &mut value,
                &line.status.glyph().to_string(),
                line.status.color(),
            );
            value.push(' ');
        }
        WorkflowViewLineKind::TreeNote => {
            let _ = palette::write_colored(&mut value, "│  ", BRAND);
        }
    }
    value
}

fn retained_workflow_continuation_prefix(line: &WorkflowViewLine) -> String {
    let mut value = workflow_rail_prefix(line.indent);
    match line.kind {
        WorkflowViewLineKind::TreeItem | WorkflowViewLineKind::TreeNote => {
            let _ = palette::write_colored(&mut value, "│  ", BRAND);
        }
        WorkflowViewLineKind::Event if line.indent > 0 => {
            let _ = palette::write_colored(&mut value, "│  ", BRAND);
        }
        WorkflowViewLineKind::Event => value.push_str("  "),
    }
    value
}

fn workflow_rail_prefix(indent: usize) -> String {
    let mut value = String::new();
    for _ in 0..indent {
        let _ = palette::write_colored(&mut value, "│  ", BRAND);
    }
    value
}

fn render_workflow_screen_rows(rows: &[String]) -> io::Result<()> {
    let mut stdout = io::stdout();
    queue!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
    for (idx, row) in rows.iter().enumerate() {
        queue!(stdout, MoveTo(0, idx as u16), Print(row))?;
    }
    use std::io::Write as _;
    stdout.flush()?;
    Ok(())
}

fn render_workflow_header_line(
    workflow_name: &str,
    record: &RunRecord,
    view_mode: LiveViewMode,
    width: usize,
) -> String {
    let mut buf = String::new();
    let _ = palette::write_colored(&mut buf, "▶", BRAND);
    buf.push(' ');
    let _ = palette::write_bold_colored(&mut buf, "workflow run", BRAND);
    let _ = palette::write_colored(&mut buf, "  ", DIM);
    let _ = palette::write_bold_colored(&mut buf, &truncate_single_line(workflow_name, 24), BRAND);
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, &compact_workflow_run_id(&record.id), DIM);
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, view_mode.as_str(), DIM);
    truncate_workflow_ansi_line(&buf, width)
}

fn retained_workflow_kv_row(label: &str, value: &str, width: usize, status: UiStatus) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, &format!("{label:<10}"), status.color());
    let _ = palette::write_colored(
        &mut buf,
        &truncate_single_line(value, width.saturating_sub(11)),
        DIM,
    );
    truncate_workflow_ansi_line(&buf, width)
}

fn retained_workflow_event_line(status: UiStatus, label: &str, detail: &str) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, status.color());
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, detail, DIM);
    buf
}

fn retained_workflow_event_line_raw(status: UiStatus, label: &str, detail: &str) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, status.color());
    if !detail.is_empty() {
        let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
        buf.push_str(detail);
    }
    buf
}

fn truncate_workflow_ansi_line(value: &str, width: usize) -> String {
    if visible_len(value) <= width {
        value.to_string()
    } else {
        wrap_with_ansi(value, width)
            .into_iter()
            .next()
            .unwrap_or_default()
    }
}

fn compact_workflow_run_id(run_id: &str) -> String {
    if run_id.chars().count() <= 18 {
        run_id.to_string()
    } else {
        let head = run_id.chars().take(12).collect::<String>();
        let tail = run_id
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        format!("{head}…{tail}")
    }
}

fn ensure_active_step_attached(
    record: &RunRecord,
    opened: &mut BTreeSet<PathBuf>,
    steps: &mut Vec<StepState>,
    printer: &mut LineStreamPrinter,
    step_count: &mut usize,
) {
    if !matches!(record.status, rupu_orchestrator::RunStatus::Running) {
        return;
    }
    let Some(step_id) = record.active_step_id.as_deref() else {
        return;
    };
    if !matches!(record.active_step_kind, None | Some(StepKind::Linear)) {
        return;
    }
    let Some(transcript_path) = record.active_step_transcript_path.clone() else {
        return;
    };
    if opened.contains(&transcript_path) {
        return;
    }

    if *step_count > 0 {
        printer.phase_separator();
    }
    *step_count += 1;

    opened.insert(transcript_path.clone());
    let tailer = TranscriptTailer::new(&transcript_path);
    let spinner = printer.step_start(step_id, record.active_step_agent.as_deref(), None, None);
    steps.push(StepState {
        tailer,
        run_id: record.id.clone(),
        step_id: step_id.to_string(),
        agent: record.active_step_agent.clone(),
        provider: None,
        model: None,
        spinner: Some(spinner),
        dispatches: BTreeMap::new(),
        promoted_actions: BTreeMap::new(),
    });
}

/// Walk `step_results.jsonl` and return findings grouped by source step,
/// excluding the awaiting (gate) step itself. Order matches the JSONL file.
/// Falls back to a single empty group if the file is unreadable.
fn load_findings_groups(log: &Path, awaiting_step_id: &str) -> Vec<(String, Vec<FindingRecord>)> {
    let Ok(bytes) = std::fs::read(log) else {
        return Vec::new();
    };
    let mut out: Vec<(String, Vec<FindingRecord>)> = Vec::new();
    for line in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(rec): Result<StepResultRecord, _> = serde_json::from_slice(line) else {
            continue;
        };
        if rec.step_id == awaiting_step_id {
            continue;
        }
        if rec.findings.is_empty() {
            continue;
        }
        out.push((rec.step_id.clone(), rec.findings));
    }
    out
}

/// Read newly-appended lines from `step_results.jsonl`. For non-panel steps
/// we open a transcript tailer for live event streaming. For panel steps
/// (`items.len() > 0` and `transcript_path` empty) we render the panelist
/// summary inline — there's nothing to tail.
#[allow(clippy::too_many_arguments)]
fn drain_step_results(
    log: &Path,
    transcript_dir: &Path,
    seen: &mut usize,
    opened: &mut BTreeSet<PathBuf>,
    steps: &mut Vec<StepState>,
    printer: &mut LineStreamPrinter,
    step_count: &mut usize,
    view_mode: LiveViewMode,
    spend: &RunSpend,
) {
    let Ok(bytes) = std::fs::read(log) else {
        return;
    };
    let lines: Vec<&[u8]> = bytes
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .collect();

    for line in lines.iter().skip(*seen) {
        *seen += 1;
        // Decode as the typed record so we get items + findings cleanly.
        let Ok(rec): Result<StepResultRecord, _> = serde_json::from_slice(line) else {
            continue;
        };
        if rec.skipped {
            continue;
        }

        if *step_count > 0 {
            printer.phase_separator();
        }
        *step_count += 1;

        // Same normalization as `retain_step_result`: a `run:` step
        // renders as fan-out only when it produced units.
        let render_kind = match rec.kind {
            StepKind::Run if !rec.items.is_empty() => StepKind::ForEach,
            StepKind::Run => StepKind::Linear,
            other => other,
        };
        match render_kind {
            StepKind::ForEach | StepKind::Parallel | StepKind::Panel => {
                render_fanout_step(&rec, printer, view_mode, spend);
            }
            StepKind::Linear
            | StepKind::Branch
            | StepKind::Split
            | StepKind::Join
            | StepKind::Loop
            | StepKind::Action
            | StepKind::ApprovalGate
            // Never produced by the normalization above.
            | StepKind::Run
            // I-39: an unrecognized future kind falls back to the generic
            // linear rendering, never a panic.
            | StepKind::Unknown => {
                // Linear step — open a tailer if we have a transcript.
                if rec.transcript_path.as_os_str().is_empty() || !rec.transcript_path.exists() {
                    // Header + immediate footer (nothing to stream).
                    let rec_label = rec
                        .codename
                        .as_deref()
                        .and_then(|c| c.parse::<rupu_codename::Codename>().ok())
                        .map(|c| c.leaf());
                    let spinner =
                        printer.step_start(&rec.step_id, rec_label.as_deref(), None, None);
                    spinner.stop();
                    if rec.success {
                        printer.step_done_priced(
                            &rec.step_id,
                            Duration::ZERO,
                            spend.step(&rec.step_id),
                        );
                    } else {
                        printer.step_failed(&rec.step_id, "no transcript");
                    }
                    continue;
                }
                if opened.contains(&rec.transcript_path) {
                    continue;
                }
                opened.insert(rec.transcript_path.clone());
                let tailer = TranscriptTailer::new(&rec.transcript_path);
                let rec_label = rec
                        .codename
                        .as_deref()
                        .and_then(|c| c.parse::<rupu_codename::Codename>().ok())
                        .map(|c| c.leaf());
                    let spinner =
                        printer.step_start(&rec.step_id, rec_label.as_deref(), None, None);
                steps.push(StepState {
                    tailer,
                    run_id: rec.run_id.clone(),
                    step_id: rec.step_id.clone(),
                    agent: None,
                    provider: None,
                    model: None,
                    spinner: Some(spinner),
                    dispatches: BTreeMap::new(),
                    promoted_actions: BTreeMap::new(),
                });
            }
        }
    }
    let _ = transcript_dir;
}

/// Render a for_each / parallel / panel step as a parent frame
/// holding N child frames at indent+1, one per item / sub-step /
/// panelist. By the time the parent record reaches us, all child
/// transcripts are complete on disk — so we replay each one fully
/// rather than tailing live.
fn render_fanout_step(
    rec: &StepResultRecord,
    printer: &mut LineStreamPrinter,
    view_mode: LiveViewMode,
    spend: &RunSpend,
) {
    // Parent header — emit the same `╭─ … ────  (kind · count)` shape
    // the linear-step header uses, with kind-specific meta. Reuse
    // `panel_start` for panels (it already wires the ticker copy);
    // for_each / parallel get a generic fanout opener.
    let parent_spinner = match rec.kind {
        StepKind::Panel => printer.panel_start(&rec.step_id, rec.items.len()),
        StepKind::ForEach => printer.fanout_start(&rec.step_id, "for_each", rec.items.len()),
        StepKind::Run => printer.fanout_start(&rec.step_id, "run", rec.items.len()),
        StepKind::Parallel => printer.fanout_start(&rec.step_id, "parallel", rec.items.len()),
        StepKind::Linear => unreachable!("render_fanout_step called for linear step"),
        StepKind::Branch => unreachable!("render_fanout_step called for branch step"),
        StepKind::Split => unreachable!("render_fanout_step called for split step"),
        StepKind::Join => unreachable!("render_fanout_step called for join step"),
        StepKind::Loop => unreachable!("render_fanout_step called for loop step"),
        StepKind::Action => unreachable!("render_fanout_step called for action step"),
        StepKind::ApprovalGate => unreachable!("render_fanout_step called for gate step"),
        // I-39: unreachable for the same reason as the arms above — every
        // caller only dispatches here for ForEach/Parallel/Panel.
        StepKind::Unknown => unreachable!("render_fanout_step called for an unknown-kind step"),
    };

    // Child frames at indent+1.
    printer.push_indent();
    for item in &rec.items {
        render_child_item(rec, item, printer, view_mode);
    }
    printer.pop_indent();
    parent_spinner.stop();

    // Parent footer — kind-specific summary.
    match rec.kind {
        StepKind::Panel => {
            printer.panel_done(
                &rec.step_id,
                rec.success,
                rec.findings.len(),
                Duration::ZERO,
                Some(spend.step(&rec.step_id)),
            );
        }
        StepKind::ForEach | StepKind::Parallel | StepKind::Run => {
            let success_count = rec.items.iter().filter(|i| i.success).count();
            let total = rec.items.len();
            printer.fanout_done(
                &rec.step_id,
                rec.success,
                success_count,
                total,
                Duration::ZERO,
                Some(spend.step(&rec.step_id)),
            );
        }
        StepKind::Linear => unreachable!(),
        StepKind::Branch => unreachable!(),
        StepKind::Split => unreachable!(),
        StepKind::Join => unreachable!(),
        StepKind::Loop => unreachable!(),
        StepKind::Action => unreachable!(),
        StepKind::ApprovalGate => unreachable!(),
        StepKind::Unknown => unreachable!(),
    }
}

/// Render one child item of a fan-out step: pre-scan the item's
/// transcript for the agent / provider / model, open a child frame
/// with a kind-appropriate headline, replay the rest of the
/// transcript inline, then close the child frame. Findings count
/// (for panels) is tallied from the parent's `findings[]`.
fn render_child_item(
    parent: &StepResultRecord,
    item: &ItemResultRecord,
    printer: &mut LineStreamPrinter,
    view_mode: LiveViewMode,
) {
    // Read the full transcript (file is complete by the time we
    // see it). Empty/missing transcripts produce a header+immediate
    // footer with no body.
    let events: Vec<TxEvent> =
        if !item.transcript_path.as_os_str().is_empty() && item.transcript_path.exists() {
            let mut tailer = TranscriptTailer::new(&item.transcript_path);
            tailer.drain()
        } else {
            Vec::new()
        };

    // Extract provider / model from the first RunStart for the meta tail.
    // Agent name isn't used as the headline — the per-item label
    // (`iter[N]` for for_each, sub_id for parallel/panel) is more
    // informative since fan-out items share an agent.
    let (provider, model) = events
        .iter()
        .find_map(|e| match e {
            TxEvent::RunStart {
                provider, model, ..
            } => Some((provider.clone(), model.clone())),
            _ => None,
        })
        .unwrap_or((String::new(), String::new()));

    // Pick the headline. For for_each, the index + a short
    // representation of the input is most useful (so the operator
    // can map "iter[3]" back to the YAML input list). For
    // parallel + panel, the sub_id (which is the YAML-declared
    // sub-step or panelist agent name) is the right label.
    let headline = match parent.kind {
        StepKind::ForEach | StepKind::Run => {
            let input_label = item_input_label(&item.item);
            if input_label.is_empty() {
                format!("iter[{}]", item.index + 1)
            } else {
                format!("iter[{}] · {}", item.index + 1, input_label)
            }
        }
        StepKind::Parallel | StepKind::Panel => item.sub_id.clone(),
        StepKind::Linear => unreachable!(),
        StepKind::Branch => unreachable!(),
        StepKind::Split => unreachable!(),
        StepKind::Join => unreachable!(),
        StepKind::Loop => unreachable!(),
        StepKind::Action => unreachable!(),
        StepKind::ApprovalGate => unreachable!(),
        StepKind::Unknown => unreachable!(),
    };

    if view_mode == LiveViewMode::Focused {
        let summary = summarize_compact_child_events(&events);
        render_focused_child_item(parent, item, &headline, &summary, printer);
        return;
    }

    // The headline replaces the agent slot in step_start so it shows
    // as the bold opener line. Provider + model still show in the
    // dim meta tail when present.
    let labelled_headline = match item.codename.as_deref() {
        Some(c) => super::codename::member_label(Some(c), &headline, None, None),
        None => headline.clone(),
    };
    let spinner = printer.step_start(
        &item.sub_id,
        Some(&labelled_headline),
        non_empty(&provider),
        non_empty(&model),
    );

    // Replay assistant chunks + tool calls. Track tokens for the
    // child's footer.
    let mut total_tokens = 0u64;
    let mut child_dur = Duration::ZERO;
    let mut child_status_override: Option<String> = None;
    for ev in events {
        match ev {
            TxEvent::AssistantMessage { content, .. } if !content.trim().is_empty() => {
                render_assistant_output(printer, &content, view_mode);
            }
            TxEvent::ToolCall { tool, input, .. } => {
                let summary = summarize_tool_input(&tool, &input);
                printer.tool_call(&tool, &summary);
            }
            TxEvent::RunComplete {
                total_tokens: t,
                duration_ms,
                status,
                error,
                ..
            } => {
                total_tokens += t;
                child_dur = Duration::from_millis(duration_ms);
                if matches!(
                    status,
                    rupu_transcript::RunStatus::Error | rupu_transcript::RunStatus::Aborted
                ) {
                    child_status_override = Some(error.unwrap_or_else(|| "unknown".into()));
                }
            }
            _ => {}
        }
    }
    spinner.stop();

    // Decide footer based on item.success (authoritative) plus any
    // RunComplete error reason from the transcript.
    let _ = ();
    if !item.success {
        let reason = child_status_override
            .clone()
            .unwrap_or_else(|| "item failed".into());
        printer.step_failed(&item.sub_id, &reason);
    } else if matches!(parent.kind, StepKind::Panel) {
        // Panel children show their findings count instead of token
        // count — that's the semantically interesting tally.
        let findings_count = parent
            .findings
            .iter()
            .filter(|f| f.source == item.sub_id)
            .count();
        printer.panelist_done(&item.sub_id, findings_count, child_dur);
    } else {
        printer.step_done(&item.sub_id, child_dur, total_tokens);
    }
}

/// Empty-string → None mapping for the meta-tail extras.
fn non_empty(s: &str) -> Option<&str> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Best-effort one-line label for a for_each item's `item:` value.
/// Strings render as themselves; other JSON types render as a short
/// `serde_json::to_string` (stripped of surrounding whitespace and
/// truncated to 60 chars). Empty/null returns empty so the headline
/// degrades to just `iter[N]`.
fn item_input_label(value: &serde_json::Value) -> String {
    let raw = match value {
        serde_json::Value::Null => return String::new(),
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.chars().count() <= 60 {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(57).collect();
        format!("{head}…")
    }
}

fn process_event(
    ev: TxEvent,
    step: &mut StepState,
    printer: &mut LineStreamPrinter,
    spend: &RunSpend,
    live_event_hook: Option<&LiveWorkflowEventHook>,
    view_mode: LiveViewMode,
) {
    match ev {
        TxEvent::RunStart {
            agent,
            provider,
            model,
            ..
        } => {
            step.agent = Some(agent);
            step.provider = Some(provider);
            step.model = Some(model);
        }
        TxEvent::AssistantMessage { content, .. } if !content.trim().is_empty() => {
            render_assistant_output(printer, &content, view_mode);
        }
        TxEvent::ToolCall {
            call_id,
            tool,
            input,
        } => match tool.as_str() {
            "dispatch_agent" => {
                // Record the in-flight dispatch so the matching
                // ToolResult can replay the child as a nested frame.
                // Don't emit a `dispatch_agent <agent>` summary line —
                // the child callout itself is the rendering.
                let agent = input
                    .get("agent")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string();
                step.dispatches
                    .insert(call_id, InFlightDispatch::Single { agent });
            }
            "dispatch_agents_parallel" => {
                step.dispatches.insert(call_id, InFlightDispatch::Parallel);
            }
            _ => {
                if is_promoted_live_tool(&tool) {
                    step.promoted_actions
                        .insert(call_id.clone(), (tool.clone(), input.clone()));
                }
                let summary = summarize_tool_input(&tool, &input);
                printer.tool_call(&tool, &summary);
            }
        },
        TxEvent::ToolResult {
            call_id,
            output,
            error,
            ..
        } => {
            match step.dispatches.remove(&call_id) {
                Some(InFlightDispatch::Single { agent }) => {
                    render_dispatch_child(&agent, &output, printer, view_mode);
                }
                Some(InFlightDispatch::Parallel) => {
                    render_dispatch_children(&output, printer, view_mode);
                }
                None => {}
            }
            if error.is_none() {
                if let Some((tool, input)) = step.promoted_actions.remove(&call_id) {
                    if let Some(hook) = live_event_hook {
                        let event = LiveWorkflowEvent::ToolSucceeded {
                            run_id: step.run_id.clone(),
                            step_id: step.step_id.clone(),
                            tool,
                            input,
                        };
                        if let Some(render) = hook(&event) {
                            printer.sideband_event(
                                render.status,
                                &render.label,
                                render.detail.as_deref(),
                            );
                        }
                    }
                }
            } else {
                step.promoted_actions.remove(&call_id);
            }
        }
        TxEvent::RunComplete {
            status,
            duration_ms,
            error,
            ..
        } => {
            if let Some(spinner) = step.spinner.take() {
                spinner.stop();
            }
            let dur = Duration::from_millis(duration_ms);
            match status {
                rupu_transcript::RunStatus::Ok => {
                    // The step's spend from the fold — the step transcript's
                    // own `total_tokens` misses its dispatched children and
                    // compaction calls. Ledger rows land before
                    // `RunComplete` is written, so this is final.
                    printer.step_done_priced(&step.step_id, dur, spend.step(&step.step_id));
                }
                rupu_transcript::RunStatus::Error | rupu_transcript::RunStatus::Aborted => {
                    let reason = error.as_deref().unwrap_or("unknown");
                    printer.step_failed(&step.step_id, reason);
                }
            }
        }
        ev @ (TxEvent::Outcome { .. }
        | TxEvent::Recovery { .. }
        | TxEvent::AssistantBlock { .. }
        | TxEvent::ToolApproval { .. }
        | TxEvent::Unknown { .. }) => {
            super::outcome_row::print_outcome_event(printer, &ev);
        }
        _ => {}
    }
}

fn is_promoted_live_tool(tool: &str) -> bool {
    matches!(
        tool,
        "issues.comment" | "issues.update_state" | "scm.prs.create"
    )
}

/// Render a `dispatch_agent` child as an indent+1 callout under the
/// parent's frame. The child transcript is fully written by the time
/// the parent's `ToolResult` arrives (synchronous-replay model — the
/// runner only emits ToolResult after `run_agent` returns), so we open
/// a tailer and drain everything inline rather than streaming.
///
/// `output` is the JSON payload from the `dispatch_agent` tool: see
/// `crates/rupu-tools/src/dispatch_agent.rs` for the shape. We need
/// `transcript_path`, `tokens_used`, and `duration_ms` from it; if any
/// are missing or the file isn't on disk yet we degrade to a
/// header+immediate footer so the parent's stream stays coherent.
fn render_dispatch_child(
    agent_name: &str,
    output: &str,
    printer: &mut LineStreamPrinter,
    view_mode: LiveViewMode,
) {
    let parsed: serde_json::Value = match serde_json::from_str(output) {
        Ok(v) => v,
        Err(_) => return,
    };
    printer.push_indent();
    render_one_child(agent_name, &parsed, printer, view_mode);
    printer.pop_indent();
}

/// Render every child of a `dispatch_agents_parallel` call. The tool
/// returns `{ results: { id: outcome, ... }, all_succeeded }`; we open
/// a single indent+1 frame and emit one child callout per id, headlined
/// by the caller-chosen id (so two `security-reviewer` calls with
/// distinct ids stay distinguishable in the output). serde_json's
/// default `Map` is BTreeMap-backed, so iteration order is alphabetical
/// — the same order the parent agent saw when it parsed the result, so
/// the rendering matches what the model is reasoning about.
fn render_dispatch_children(
    output: &str,
    printer: &mut LineStreamPrinter,
    view_mode: LiveViewMode,
) {
    let parsed: serde_json::Value = match serde_json::from_str(output) {
        Ok(v) => v,
        Err(_) => return,
    };
    let Some(results) = parsed.get("results").and_then(|v| v.as_object()) else {
        return;
    };
    if results.is_empty() {
        return;
    }
    printer.push_indent();
    for (id, outcome) in results.iter() {
        render_one_child(id, outcome, printer, view_mode);
    }
    printer.pop_indent();
}

/// Render one child callout: open frame, replay the persisted
/// transcript inline, close frame. Shared between the single-dispatch
/// and parallel-dispatch renderers.
fn render_one_child(
    headline: &str,
    outcome: &serde_json::Value,
    printer: &mut LineStreamPrinter,
    view_mode: LiveViewMode,
) {
    let transcript_path = outcome["transcript_path"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_default();
    let tokens_used = outcome["tokens_used"].as_u64().unwrap_or(0);
    let duration_ms = outcome["duration_ms"].as_u64().unwrap_or(0);
    let success = outcome["ok"].as_bool().unwrap_or(true);
    let dispatch_error = outcome["error"].as_str();

    let events: Vec<TxEvent> =
        if !transcript_path.as_os_str().is_empty() && transcript_path.exists() {
            TranscriptTailer::new(&transcript_path).drain()
        } else {
            Vec::new()
        };

    let (provider, model) = events
        .iter()
        .find_map(|e| match e {
            TxEvent::RunStart {
                provider, model, ..
            } => Some((provider.clone(), model.clone())),
            _ => None,
        })
        .unwrap_or((String::new(), String::new()));

    if view_mode == LiveViewMode::Focused {
        let mut summary = summarize_compact_child_events(&events);
        if summary.provider.is_empty() {
            summary.provider = provider.clone();
        }
        if summary.model.is_empty() {
            summary.model = model.clone();
        }
        if !success && summary.error.is_none() {
            summary.error = dispatch_error.map(ToOwned::to_owned);
        }
        render_focused_dispatch_child(headline, success, &summary, printer);
        return;
    }

    let spinner = printer.step_start(
        headline,
        Some(headline),
        non_empty(&provider),
        non_empty(&model),
    );
    for ev in events {
        match ev {
            TxEvent::AssistantMessage { content, .. } if !content.trim().is_empty() => {
                render_assistant_output(printer, &content, view_mode);
            }
            TxEvent::ToolCall { tool, input, .. } => {
                let summary = summarize_tool_input(&tool, &input);
                printer.tool_call(&tool, &summary);
            }
            _ => {}
        }
    }
    spinner.stop();
    if success {
        printer.step_done(headline, Duration::from_millis(duration_ms), tokens_used);
    } else {
        let reason = dispatch_error.unwrap_or("dispatch failed");
        printer.step_failed(headline, reason);
    }
}

fn flush_all_tailers(
    steps: &mut [StepState],
    printer: &mut LineStreamPrinter,
    spend: &RunSpend,
    view_mode: LiveViewMode,
) {
    for step in steps.iter_mut() {
        let events = step.tailer.drain();
        for ev in events {
            process_event(ev, step, printer, spend, None, view_mode);
        }
        if let Some(spinner) = step.spinner.take() {
            spinner.stop();
        }
    }
}

fn render_assistant_output(
    printer: &mut LineStreamPrinter,
    content: &str,
    view_mode: LiveViewMode,
) {
    match view_mode {
        LiveViewMode::Full => printer.assistant_chunk(content),
        LiveViewMode::Focused => printer.sideband_event(
            UiStatus::Active,
            "assistant output",
            Some(&truncate_single_line(content, 96)),
        ),
        LiveViewMode::Compact => {}
    }
}

#[derive(Debug, Default, Clone)]
struct CompactChildSummary {
    provider: String,
    model: String,
    assistant_summary: Option<String>,
    tool_calls: usize,
    total_tokens: u64,
    duration_ms: u64,
    error: Option<String>,
}

fn summarize_compact_child_events(events: &[TxEvent]) -> CompactChildSummary {
    let mut out = CompactChildSummary::default();
    for ev in events {
        match ev {
            TxEvent::RunStart {
                provider, model, ..
            } => {
                if out.provider.is_empty() {
                    out.provider = provider.clone();
                }
                if out.model.is_empty() {
                    out.model = model.clone();
                }
            }
            TxEvent::AssistantMessage { content, .. }
                if !content.trim().is_empty() && out.assistant_summary.is_none() =>
            {
                out.assistant_summary = Some(truncate_single_line(content, 84));
            }
            TxEvent::ToolCall { .. } => {
                out.tool_calls += 1;
            }
            TxEvent::RunComplete {
                total_tokens,
                duration_ms,
                status,
                error,
                ..
            } => {
                out.total_tokens += total_tokens;
                out.duration_ms = *duration_ms;
                if matches!(
                    status,
                    rupu_transcript::RunStatus::Error | rupu_transcript::RunStatus::Aborted
                ) {
                    out.error = error.clone();
                }
            }
            _ => {}
        }
    }
    out
}

fn render_focused_child_item(
    parent: &StepResultRecord,
    item: &ItemResultRecord,
    headline: &str,
    summary: &CompactChildSummary,
    printer: &mut LineStreamPrinter,
) {
    let status = if item.success {
        UiStatus::Complete
    } else {
        UiStatus::Failed
    };
    let detail = compact_child_detail(
        status,
        &summary.provider,
        &summary.model,
        summary.duration_ms,
        summary.total_tokens,
        match parent.kind {
            StepKind::Panel => Some(
                parent
                    .findings
                    .iter()
                    .filter(|finding| finding.source == item.sub_id)
                    .count(),
            ),
            _ => None,
        },
    );
    printer.tree_item(headline, status, Some(&detail));
    if !item.success {
        let reason = summary.error.as_deref().unwrap_or("item failed");
        printer.tree_note(&format!("error  {}", truncate_single_line(reason, 88)));
    } else if let Some(note) = compact_child_note(summary) {
        printer.tree_note(&note);
    }
}

fn render_focused_dispatch_child(
    headline: &str,
    success: bool,
    summary: &CompactChildSummary,
    printer: &mut LineStreamPrinter,
) {
    let status = if success {
        UiStatus::Complete
    } else {
        UiStatus::Failed
    };
    let detail = compact_child_detail(
        status,
        &summary.provider,
        &summary.model,
        summary.duration_ms,
        summary.total_tokens,
        None,
    );
    printer.tree_item(headline, status, Some(&detail));
    if !success {
        let reason = summary.error.as_deref().unwrap_or("dispatch failed");
        printer.tree_note(&format!("error  {}", truncate_single_line(reason, 88)));
    } else if let Some(note) = compact_child_note(summary) {
        printer.tree_note(&note);
    }
}

fn compact_child_detail(
    status: UiStatus,
    provider: &str,
    model: &str,
    duration_ms: u64,
    total_tokens: u64,
    findings_count: Option<usize>,
) -> String {
    let mut parts = Vec::new();
    if !model.is_empty() {
        parts.push(truncate_single_line(model, 24));
    } else if !provider.is_empty() {
        parts.push(truncate_single_line(provider, 18));
    }
    if let Some(findings_count) = findings_count {
        parts.push(if findings_count == 1 {
            "1 finding".to_string()
        } else {
            format!("{findings_count} findings")
        });
    } else {
        parts.push(match status {
            UiStatus::Failed => "failed".to_string(),
            _ => "done".to_string(),
        });
    }
    if duration_ms > 0 {
        parts.push(compact_duration(duration_ms));
    }
    if total_tokens > 0 {
        parts.push(format!("{total_tokens} tokens"));
    }
    parts.join("  ·  ")
}

fn compact_child_note(summary: &CompactChildSummary) -> Option<String> {
    if let Some(text) = summary.assistant_summary.as_deref() {
        return Some(format!(
            "assistant output  {}",
            truncate_single_line(text, 88)
        ));
    }
    if summary.tool_calls > 0 {
        let noun = if summary.tool_calls == 1 {
            "tool call"
        } else {
            "tool calls"
        };
        return Some(format!("{} {}", summary.tool_calls, noun));
    }
    None
}

fn compact_duration(duration_ms: u64) -> String {
    if duration_ms >= 1_000 {
        format!("{:.1}s", duration_ms as f64 / 1_000.0)
    } else {
        format!("{duration_ms}ms")
    }
}

fn render_workflow_intro(
    printer: &mut LineStreamPrinter,
    record: &RunRecord,
    view_mode: LiveViewMode,
) {
    if view_mode != LiveViewMode::Focused {
        return;
    }
    printer.sideband_event(
        workflow_run_status(record.status.as_str()),
        "status",
        Some(record.status.as_str()),
    );
    if let Some(issue_ref) = record.issue_ref.as_deref() {
        printer.sideband_event(
            UiStatus::Active,
            "issue",
            Some(&truncate_single_line(issue_ref, 96)),
        );
    }
    let workspace = format!(
        "{}  ·  {}",
        record.workspace_id,
        truncate_single_line(&record.workspace_path.display().to_string(), 72)
    );
    printer.sideband_event(UiStatus::Active, "workspace", Some(&workspace));
    let mut route = Vec::new();
    if let Some(backend) = record.backend_id.as_deref() {
        route.push(format!("backend {backend}"));
    }
    if let Some(worker) = record.worker_id.as_deref() {
        route.push(format!("worker {worker}"));
    }
    if !route.is_empty() {
        printer.sideband_event(UiStatus::Active, "route", Some(&route.join("  ·  ")));
    }
}

fn workflow_run_status(status: &str) -> UiStatus {
    match status {
        "completed" => UiStatus::Complete,
        "failed" | "rejected" => UiStatus::Failed,
        "awaiting_approval" => UiStatus::Awaiting,
        "running" => UiStatus::Working,
        _ => UiStatus::Active,
    }
}

fn workflow_ticker_message(workflow_name: &str, record: Option<&RunRecord>) -> String {
    let Some(record) = record else {
        return format!("workflow {workflow_name}  ·  starting");
    };
    if let Some(step_id) = record.active_step_id.as_deref() {
        return format!("workflow {workflow_name}  ·  {step_id}");
    }
    match record.status {
        rupu_orchestrator::RunStatus::Pending => format!("workflow {workflow_name}  ·  pending"),
        rupu_orchestrator::RunStatus::Running => format!("workflow {workflow_name}  ·  running"),
        rupu_orchestrator::RunStatus::Completed => format!("workflow {workflow_name}  ·  complete"),
        rupu_orchestrator::RunStatus::Failed => format!("workflow {workflow_name}  ·  failed"),
        rupu_orchestrator::RunStatus::Rejected => format!("workflow {workflow_name}  ·  rejected"),
        rupu_orchestrator::RunStatus::Cancelled => {
            format!("workflow {workflow_name}  ·  cancelled")
        }
        rupu_orchestrator::RunStatus::AwaitingApproval => {
            let step = record.awaiting_step_id.as_deref().unwrap_or("approval");
            format!("workflow {workflow_name}  ·  awaiting {step}")
        }
        rupu_orchestrator::RunStatus::Paused => format!("workflow {workflow_name}  ·  paused"),
    }
}

/// Produce a short summary for a tool call to show in the timeline.
pub fn tool_summary(tool: &str, input: &serde_json::Value) -> String {
    summarize_tool_input(tool, input)
}

fn summarize_tool_input(tool: &str, input: &serde_json::Value) -> String {
    // Helpers — `s_str(field)` reads a top-level string field; `truncate`
    // caps at width with an ellipsis. Pulled out so per-tool arms below
    // read as a flat dispatch table.
    let s_str = |k: &str| -> Option<String> {
        input
            .get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
    };
    let truncate = |s: String, max: usize| -> String {
        if s.chars().count() > max {
            let cut: String = s.chars().take(max).collect();
            format!("{cut}…")
        } else {
            s
        }
    };
    let owner_repo = || -> Option<String> {
        let owner = s_str("owner")?;
        let repo = s_str("repo")?;
        Some(format!("{owner}/{repo}"))
    };

    match tool {
        // ── built-in tools ───────────────────────────────────────────
        "bash" => s_str("command")
            .map(|s| truncate(s, 72))
            .unwrap_or_default(),
        "write_file" | "edit_file" => s_str("path").unwrap_or_default(),
        "read_file" => s_str("path").unwrap_or_default(),
        "glob" => s_str("pattern").unwrap_or_default(),
        "grep" => {
            let pattern = s_str("pattern").unwrap_or_default();
            let path = s_str("path").unwrap_or_default();
            match (pattern.is_empty(), path.is_empty()) {
                (false, false) => format!("{pattern}  ·  {path}"),
                (false, true) => pattern,
                (true, false) => path,
                _ => String::new(),
            }
        }
        "dispatch_agent" => {
            let agent = s_str("agent").unwrap_or_else(|| "?".into());
            let prompt = s_str("prompt").unwrap_or_default();
            if prompt.is_empty() {
                agent
            } else {
                format!("{agent}  ·  {}", truncate(prompt, 56))
            }
        }
        "dispatch_agents_parallel" => {
            let count = input
                .get("agents")
                .and_then(|value| value.as_array())
                .map(|agents| agents.len())
                .unwrap_or(0);
            let max_parallel = input.get("max_parallel").and_then(|value| value.as_u64());
            match (count, max_parallel) {
                (0, Some(limit)) => format!("parallel  ·  max {limit}"),
                (count, Some(limit)) => format!("{count} child agents  ·  max {limit}"),
                (count, None) => format!("{count} child agents"),
            }
        }

        // ── MCP scm.* tools ──────────────────────────────────────────
        "scm.repos.get" | "scm.repos.list" => owner_repo().unwrap_or_default(),
        "scm.branches.list" | "scm.branches.create" => owner_repo().unwrap_or_default(),
        "scm.files.read" => {
            // Show `<owner>/<repo>:<path>` so the operator can see WHICH
            // file is being fetched, not just the owner.
            let or = owner_repo().unwrap_or_default();
            let path = s_str("path").unwrap_or_default();
            if or.is_empty() {
                path
            } else if path.is_empty() {
                or
            } else {
                format!("{or}:{path}")
            }
        }
        "scm.prs.list" => owner_repo().unwrap_or_default(),
        "scm.prs.get" | "scm.prs.diff" | "scm.prs.comment" => {
            // PR refs include `pr` (number); show `<owner>/<repo>#<N>`.
            let or = owner_repo().unwrap_or_default();
            let pr = input.get("pr").and_then(|v| v.as_u64());
            match (or.is_empty(), pr) {
                (false, Some(n)) => format!("{or}#{n}"),
                (false, None) => or,
                (true, Some(n)) => format!("#{n}"),
                _ => String::new(),
            }
        }
        "scm.prs.create" => {
            let or = owner_repo().unwrap_or_default();
            let title = s_str("title").unwrap_or_default();
            if title.is_empty() {
                or
            } else {
                truncate(format!("{or}: {title}"), 72)
            }
        }

        // ── MCP issues.* tools ───────────────────────────────────────
        "issues.list" => s_str("project").unwrap_or_default(),
        "issues.get" => {
            let project = s_str("project").unwrap_or_default();
            let n = input.get("number").and_then(|v| v.as_u64());
            match (project.is_empty(), n) {
                (false, Some(n)) => format!("{project}#{n}"),
                (false, None) => project,
                (true, Some(n)) => format!("#{n}"),
                _ => String::new(),
            }
        }
        "issues.comment" => {
            let project = s_str("project").unwrap_or_default();
            let n = input.get("number").and_then(|v| v.as_u64());
            let target = match (project.is_empty(), n) {
                (false, Some(n)) => format!("{project}#{n}"),
                (false, None) => project,
                (true, Some(n)) => format!("#{n}"),
                _ => "issue".to_string(),
            };
            format!("commented on {target}")
        }
        "issues.update_state" => {
            let project = s_str("project").unwrap_or_default();
            let n = input.get("number").and_then(|v| v.as_u64());
            let state = s_str("state").unwrap_or_else(|| "updated".into());
            let target = match (project.is_empty(), n) {
                (false, Some(n)) => format!("{project}#{n}"),
                (false, None) => project,
                (true, Some(n)) => format!("#{n}"),
                _ => "issue".to_string(),
            };
            format!("{target} → {state}")
        }
        "issues.create" => {
            let project = s_str("project").unwrap_or_default();
            let title = s_str("title").unwrap_or_default();
            if title.is_empty() {
                project
            } else {
                truncate(format!("{project}: {title}"), 72)
            }
        }

        // ── unknown tool: first string field, truncated ──────────────
        _ => {
            if let Some(obj) = input.as_object() {
                for (_, v) in obj.iter().take(1) {
                    if let Some(s) = v.as_str() {
                        return truncate(s.trim().to_string(), 60);
                    }
                }
            }
            String::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    fn write_transcript(path: &Path, events: &[TxEvent]) {
        let mut buf = String::new();
        for event in events {
            buf.push_str(&serde_json::to_string(event).unwrap());
            buf.push('\n');
        }
        std::fs::write(path, buf).unwrap();
    }

    fn sample_run_record() -> RunRecord {
        RunRecord {
            customer: None,
            id: "run_test".into(),
            workflow_name: "demo".into(),
            status: rupu_orchestrator::RunStatus::Running,
            inputs: BTreeMap::new(),
            event: None,
            workspace_id: "ws".into(),
            workspace_path: PathBuf::from("/tmp/ws"),
            transcript_dir: PathBuf::from("/tmp/transcripts"),
            started_at: Utc::now(),
            finished_at: None,
            error_message: None,
            awaiting: Vec::new(),
            awaiting_step_id: None,
            approval_prompt: None,
            awaiting_since: None,
            expires_at: None,
            resume_requested_at: None,
            resume_claimed_at: None,
            resume_claimed_by: None,
            resume_mode: None,
            resume_gate_id: None,
            resume_approver: None,
            resume_rerequested_at: None,
            reject_cleanup_pending: None,
            engagement_profiles: Vec::new(),
            permission_mode: None,
            issue_ref: None,
            issue: None,
            parent_run_id: None,
            backend_id: None,
            worker_id: None,
            artifact_manifest_path: None,
            runner_pid: None,
            source_wake_id: None,
            active_step_id: None,
            active_step_kind: None,
            active_step_agent: None,
            active_step_transcript_path: None,
            final_output: None,
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        }
    }

    /// A run parked at its one gate `gate`, in a fresh store.
    fn parked_at_gate(dir: &Path) -> (rupu_orchestrator::RunStore, RunRecord) {
        let store = rupu_orchestrator::RunStore::new(dir.join("runs"));
        let mut record = sample_run_record();
        record.id = "run_parked".into();
        record.status = rupu_orchestrator::RunStatus::AwaitingApproval;
        record.awaiting = vec![rupu_orchestrator::runs::AwaitingGate {
            step_id: "gate".into(),
            prompt: Some("Ship?".into()),
            since: Utc::now(),
            expires_at: None,
        }];
        record.sync_awaiting_compat();
        let record = store
            .create(
                record,
                "name: demo\nsteps:\n  - id: gate\n    approval:\n      prompt: Ship?\n",
            )
            .unwrap();
        (store, record)
    }

    /// The operator's `a` arrives after another process approved the gate:
    /// the store refuses it (the first decision stands), the prompt ends as
    /// if its watch had stopped it — not as an approval to resume, not as
    /// an error — and the record holds the one decision, the other's.
    #[test]
    fn an_approve_refused_after_a_decision_elsewhere_ends_the_prompt_as_moved() {
        let dir = tempdir().unwrap();
        let (store, record) = parked_at_gate(dir.path());
        store
            .approve_gate(&record.id, "alice", Utc::now(), Some("gate"))
            .unwrap();

        let gate = GatePrompt {
            run_id: &record.id,
            record: &record,
            step_id: "gate",
            prompt: "Ship?",
            step_results_log: &dir.path().join("step_results.jsonl"),
        };
        let mut printer = LineStreamPrinter::new();
        let end = gate.approve(&mut printer, &store, "bob").unwrap();

        assert!(matches!(end, GateEnd::Moved), "not an approval of its own");
        let decisions = store.load(&record.id).unwrap().gate_decisions;
        assert_eq!(decisions.len(), 1, "applied once: {decisions:?}");
        assert_eq!(decisions[0].approver.as_deref(), Some("alice"));
    }

    /// With the gate still parked, `a` is this prompt's own approval.
    #[test]
    fn an_approve_with_the_gate_still_parked_is_this_prompts() {
        let dir = tempdir().unwrap();
        let (store, record) = parked_at_gate(dir.path());
        let gate = GatePrompt {
            run_id: &record.id,
            record: &record,
            step_id: "gate",
            prompt: "Ship?",
            step_results_log: &dir.path().join("step_results.jsonl"),
        };
        let mut printer = LineStreamPrinter::new();
        let end = gate.approve(&mut printer, &store, "bob").unwrap();
        assert!(matches!(
            end,
            GateEnd::Outcome(AttachOutcome::Approved { ref awaited_step_id }) if awaited_step_id == "gate"
        ));
    }

    #[test]
    fn moved_note_names_the_decision_its_actor_and_how_the_run_ended() {
        let dir = tempdir().unwrap();
        let (store, record) = parked_at_gate(dir.path());
        assert!(gate_still_parked(&record, Some("gate")));

        // A legacy rejection: its cleanup marker says who.
        store
            .reject_gate(&record.id, "carol", "not today", Utc::now(), Some("gate"))
            .unwrap();
        let rejected = store.load(&record.id).unwrap();
        assert!(!gate_still_parked(&rejected, Some("gate")));
        assert_eq!(
            gate_moved_note(&store, &rejected, "gate", record.awaiting_since),
            "gate `gate` was rejected elsewhere by carol (via human): not today"
        );

        // Recorded for a runner, not applied yet.
        let mut decided = record.clone();
        decided.status = rupu_orchestrator::RunStatus::Running;
        decided.awaiting.clear();
        decided.sync_awaiting_compat();
        decided.gate_decisions = vec![rupu_orchestrator::runs::GateDecision {
            step_id: "gate".into(),
            verdict: rupu_orchestrator::runs::GateVerdict::Approved,
            via: "timeout".into(),
            approver: None,
            reason: None,
            decided_at: Utc::now(),
        }];
        assert_eq!(
            gate_moved_note(&store, &decided, "gate", record.awaiting_since),
            "gate `gate` was approved elsewhere (via timeout)"
        );

        // Applied already, by a runner faster than the watch: the gate's
        // decision row says who. One from before the gate parked does not.
        let mut completed = record.clone();
        completed.status = rupu_orchestrator::RunStatus::Completed;
        completed.awaiting.clear();
        completed.sync_awaiting_compat();
        let row = |approver: &str| {
            let mut result = rupu_orchestrator::runner::gate_decision_result(
                "gate",
                "approved",
                "human",
                Some(approver),
                None,
                None,
            );
            result.run_id = record.id.clone();
            rupu_orchestrator::runs::StepResultRecord::from(&result)
        };
        store.append_step_result(&record.id, &row("dave")).unwrap();
        assert_eq!(
            gate_moved_note(&store, &completed, "gate", record.awaiting_since),
            "gate `gate` was approved elsewhere by dave (via human)"
        );
        assert_eq!(
            gate_moved_note(
                &store,
                &completed,
                "gate",
                Some(Utc::now() + chrono::Duration::hours(1))
            ),
            "the run ended `completed` while gate `gate` waited"
        );

        let mut cancelled = record.clone();
        cancelled.status = rupu_orchestrator::RunStatus::Cancelled;
        cancelled.error_message = Some("cancelled by operator".into());
        assert_eq!(
            moved_note(&cancelled, "gate", None),
            "the run was cancelled elsewhere while gate `gate` waited: cancelled by operator"
        );
    }

    /// The takeover clock runs only once armed, only while a recorded
    /// decision has no runner and no resume request, and restarts when
    /// either shows up.
    #[test]
    fn orphan_watch_fires_only_for_an_unattended_decision() {
        let dir = tempdir().unwrap();
        let (store, record) = parked_at_gate(dir.path());
        store
            .approve_gate(&record.id, "alice", Utc::now(), Some("gate"))
            .unwrap();
        let decided = store.load(&record.id).unwrap();

        let mut disabled = OrphanWatch::new(false);
        disabled.arm();
        disabled.since = Some(Instant::now() - TAKE_OVER_GRACE);
        assert!(
            !disabled.tick(&store, &decided),
            "a watcher never takes over"
        );

        let mut watch = OrphanWatch::new(true);
        assert!(!watch.tick(&store, &decided), "inert until armed");
        watch.arm();
        assert!(!watch.tick(&store, &decided), "the grace starts now");
        watch.since = Some(Instant::now() - TAKE_OVER_GRACE);
        assert!(
            watch.tick(&store, &decided),
            "nothing came within the grace"
        );

        let mut requested = decided.clone();
        requested.resume_requested_at = Some(Utc::now());
        assert!(!watch.tick(&store, &requested), "a resume worker is coming");
        assert!(watch.since.is_none(), "and the clock restarts");

        let mut running = decided.clone();
        running.runner_pid = Some(std::process::id());
        let _runner = store.register_runner(&running.id);
        watch.since = Some(Instant::now() - TAKE_OVER_GRACE);
        assert!(!watch.tick(&store, &running), "a live runner applies it");
    }

    #[test]
    fn item_input_label_strings_pass_through() {
        assert_eq!(
            item_input_label(&serde_json::json!("src/foo.rs")),
            "src/foo.rs"
        );
    }

    #[test]
    fn item_input_label_null_returns_empty() {
        assert_eq!(item_input_label(&serde_json::Value::Null), "");
    }

    #[test]
    fn item_input_label_blank_string_returns_empty() {
        assert_eq!(item_input_label(&serde_json::json!("   ")), "");
    }

    #[test]
    fn item_input_label_truncates_long_strings() {
        let long = "a".repeat(120);
        let label = item_input_label(&serde_json::Value::String(long));
        // 57 chars + ellipsis = 58 chars total. The cap is 60 so 58
        // is the ceiling we land on for any string > 60 chars.
        assert_eq!(label.chars().count(), 58);
        assert!(label.ends_with('…'));
    }

    #[test]
    fn item_input_label_renders_objects_as_compact_json() {
        let obj = serde_json::json!({"path": "src/foo.rs", "line": 42});
        let label = item_input_label(&obj);
        // Should be a compact JSON form — exact key order isn't
        // guaranteed but the path string should appear somewhere.
        assert!(label.contains("src/foo.rs"));
    }

    #[test]
    fn non_empty_filters_blank() {
        assert_eq!(non_empty("anthropic"), Some("anthropic"));
        assert_eq!(non_empty(""), None);
    }

    #[test]
    fn tool_summary_makes_issue_comment_explicit() {
        let input = serde_json::json!({"project":"Section9Labs/rupu-sandbox-gh","number":8});
        assert_eq!(
            tool_summary("issues.comment", &input),
            "commented on Section9Labs/rupu-sandbox-gh#8"
        );
    }

    #[test]
    fn tool_summary_makes_issue_state_change_explicit() {
        let input = serde_json::json!({"project":"Section9Labs/rupu-sandbox-gh","number":8,"state":"closed"});
        assert_eq!(
            tool_summary("issues.update_state", &input),
            "Section9Labs/rupu-sandbox-gh#8 → closed"
        );
    }

    /// A run in `<dir>/runs` whose usage ledger bills 1M input tokens to
    /// `understand` and 1M output tokens to `implement` on a model with a
    /// built-in price ($3 in / $15 out per Mtok).
    fn spend_fixture(dir: &Path) -> Arc<RunSpend> {
        use rupu_orchestrator::usage_ledger::{LedgerKind, LedgerRow, UsageLedger, LEDGER_VERSION};
        let store = rupu_orchestrator::RunStore::new(dir.join("runs"));
        store
            .create(sample_run_record(), "name: demo\nsteps: []\n")
            .unwrap();
        let ledger = UsageLedger::open(store.usage_ledger_path("run_test"));
        for (id, step, input, output) in [
            ("r1", "understand", 1_000_000, 0),
            ("r2", "implement", 0, 1_000_000),
        ] {
            ledger.append(&LedgerRow {
                v: LEDGER_VERSION,
                id: id.into(),
                at: Utc::now(),
                kind: LedgerKind::Turn,
                step_id: Some(step.into()),
                unit_index: None,
                unit_key: None,
                agent_run_id: format!("ag_{step}"),
                parent_agent_run_id: None,
                transcript: dir.join(format!("absent/{step}.jsonl")),
                agent: "planner".into(),
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                input_tokens: input,
                output_tokens: output,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                served_model: None,
                rollup: false,
            });
        }
        RunSpend::new(
            &store.root,
            "run_test",
            &rupu_config::PricingConfig::default(),
        )
    }

    #[test]
    fn run_spend_prices_each_step_and_the_run_from_the_fold() {
        let dir = tempdir().unwrap();
        let spend = spend_fixture(dir.path());
        assert_eq!(
            spend.step("understand"),
            StepUsage {
                tokens: 1_000_000,
                cost: Some(3.0)
            }
        );
        assert_eq!(
            spend.step("implement"),
            StepUsage {
                tokens: 1_000_000,
                cost: Some(15.0)
            }
        );
        assert_eq!(
            spend.step("never-ran"),
            StepUsage {
                tokens: 0,
                cost: None
            }
        );
        assert_eq!(
            spend.run(),
            StepUsage {
                tokens: 2_000_000,
                cost: Some(18.0)
            }
        );
    }

    fn linear_step_record(step_id: &str) -> StepResultRecord {
        StepResultRecord {
            codename: None,
            run_outcome: None,
            step_id: step_id.into(),
            run_id: format!("run_{step_id}"),
            transcript_path: PathBuf::new(),
            output: String::new(),
            success: true,
            skipped: false,
            rendered_prompt: String::new(),
            kind: StepKind::Linear,
            items: Vec::new(),
            findings: Vec::new(),
            iterations: 0,
            resolved: true,
            finished_at: Utc::now(),
            loop_iteration: None,
            host: None,
            cause: None,
            error: None,
            started_at: None,
        }
    }

    #[test]
    fn live_retained_step_line_carries_the_folds_tokens_and_cost() {
        let dir = tempdir().unwrap();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state =
            WorkflowInteractiveState::new(0).with_spend(Some(spend_fixture(dir.path())));
        append_step_result_lines(
            &mut state,
            &linear_step_record("implement"),
            LiveViewMode::Focused,
            &prefs,
        );
        let texts: Vec<&str> = state.lines.iter().map(|l| l.text.as_str()).collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("implement") && t.contains("1000000 tokens · $15.00")),
            "{texts:?}"
        );

        // The static snapshot (no store attached) keeps its old detail.
        let mut snapshot = WorkflowInteractiveState::new(0);
        append_step_result_lines(
            &mut snapshot,
            &linear_step_record("implement"),
            LiveViewMode::Focused,
            &prefs,
        );
        assert!(snapshot.lines.iter().all(|l| !l.text.contains("tokens")));
    }

    #[test]
    fn process_event_emits_live_hook_for_promoted_tool_success() {
        let dir = tempdir().unwrap();
        let transcript = dir.path().join("step.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_hook = Arc::clone(&captured);
        let hook: LiveWorkflowEventHook = Arc::new(move |event| {
            let LiveWorkflowEvent::ToolSucceeded { tool, input, .. } = event;
            captured_hook.lock().unwrap().push(format!(
                "{}:{}",
                tool,
                input
                    .get("state")
                    .and_then(|value| value.as_str())
                    .unwrap_or("ok")
            ));
            Some(LiveWorkflowRender {
                status: UiStatus::Working,
                label: "updated".into(),
                detail: None,
            })
        });
        let mut step = StepState {
            tailer: TranscriptTailer::new(&transcript),
            run_id: "run_live".into(),
            step_id: "finish".into(),
            agent: None,
            provider: None,
            model: None,
            spinner: None,
            dispatches: BTreeMap::new(),
            promoted_actions: BTreeMap::new(),
        };
        let mut printer = LineStreamPrinter::new();
        let spend = RunSpend::new(
            &dir.path().join("runs"),
            "run_live",
            &rupu_config::PricingConfig::default(),
        );

        process_event(
            TxEvent::ToolCall {
                call_id: "call_1".into(),
                tool: "issues.update_state".into(),
                input: serde_json::json!({
                    "project":"Section9Labs/rupu-sandbox-gh",
                    "number":8,
                    "state":"closed"
                }),
            },
            &mut step,
            &mut printer,
            &spend,
            Some(&hook),
            LiveViewMode::Focused,
        );
        process_event(
            TxEvent::ToolResult {
                call_id: "call_1".into(),
                output: "ok".into(),
                error: None,
                duration_ms: 1,
                structured: None,
            },
            &mut step,
            &mut printer,
            &spend,
            Some(&hook),
            LiveViewMode::Focused,
        );

        assert_eq!(
            captured.lock().unwrap().as_slice(),
            &["issues.update_state:closed".to_string()]
        );
    }

    #[test]
    fn active_step_attach_opens_linear_transcript_before_step_result() {
        let dir = tempdir().unwrap();
        let transcript = dir.path().join("step.jsonl");
        let mut record = sample_run_record();
        record.active_step_id = Some("implement".into());
        record.active_step_kind = Some(StepKind::Linear);
        record.active_step_agent = Some("builder".into());
        record.active_step_transcript_path = Some(transcript.clone());

        let mut opened = BTreeSet::new();
        let mut steps = Vec::new();
        let mut printer = LineStreamPrinter::new();
        let mut step_count = 0usize;

        ensure_active_step_attached(
            &record,
            &mut opened,
            &mut steps,
            &mut printer,
            &mut step_count,
        );

        assert!(opened.contains(&transcript));
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].step_id, "implement");
        assert_eq!(steps[0].agent.as_deref(), Some("builder"));
        assert_eq!(step_count, 1);
    }

    #[test]
    fn active_step_attach_ignores_non_linear_steps() {
        let dir = tempdir().unwrap();
        let transcript = dir.path().join("step.jsonl");
        let mut record = sample_run_record();
        record.active_step_id = Some("fanout".into());
        record.active_step_kind = Some(StepKind::ForEach);
        record.active_step_transcript_path = Some(transcript);

        let mut opened = BTreeSet::new();
        let mut steps = Vec::new();
        let mut printer = LineStreamPrinter::new();
        let mut step_count = 0usize;

        ensure_active_step_attached(
            &record,
            &mut opened,
            &mut steps,
            &mut printer,
            &mut step_count,
        );

        assert!(opened.is_empty());
        assert!(steps.is_empty());
        assert_eq!(step_count, 0);
    }

    #[test]
    fn retained_workflow_screen_rows_respect_width_and_height() {
        let mut record = sample_run_record();
        record.issue_ref = Some("github:Section9Labs/rupu/issues/42".into());
        record.active_step_id = Some("implement".into());
        record.active_step_agent = Some("builder".into());
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = WorkflowInteractiveState::new(0);
        state.push_line(
            UiStatus::Active,
            "assistant output  ·  this is a deliberately long workflow event line that should wrap cleanly inside the retained workflow screen",
        );
        let rows = build_workflow_screen_rows_for_size(
            "demo",
            &record,
            &mut state,
            LiveViewMode::Focused,
            &prefs,
            52,
            14,
        );
        assert!(rows.len() <= 14);
        assert!(rows.iter().all(|row| visible_len(row) <= 52));
    }

    #[test]
    fn retained_workflow_viewport_can_reach_oldest_rows() {
        let mut record = sample_run_record();
        record.active_step_id = Some("implement".into());
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = WorkflowInteractiveState::new(0);
        for index in 0..800 {
            state.push_line(UiStatus::Active, format!("workflow line {index:03}"));
        }
        state.viewport.jump_top();
        let rows = build_workflow_screen_rows_for_size(
            "demo",
            &record,
            &mut state,
            LiveViewMode::Focused,
            &prefs,
            72,
            16,
        );
        assert!(rows.iter().any(|row| row.contains("workflow line 000")));
        assert!(!rows.iter().any(|row| row.contains("workflow line 799")));
    }

    #[test]
    fn retained_workflow_viewport_keeps_oldest_rows_visible_when_history_grows() {
        let mut record = sample_run_record();
        record.active_step_id = Some("implement".into());
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = WorkflowInteractiveState::new(0);
        for index in 0..160 {
            state.push_line(UiStatus::Active, format!("workflow line {index:03}"));
        }
        state.viewport.jump_top();

        let initial_rows = build_workflow_screen_rows_for_size(
            "demo",
            &record,
            &mut state,
            LiveViewMode::Focused,
            &prefs,
            72,
            16,
        );
        assert!(initial_rows
            .iter()
            .any(|row| row.contains("workflow line 000")));
        assert!(!initial_rows
            .iter()
            .any(|row| row.contains("workflow line 159")));

        for index in 160..320 {
            state.push_line(UiStatus::Active, format!("workflow line {index:03}"));
        }

        let grown_rows = build_workflow_screen_rows_for_size(
            "demo",
            &record,
            &mut state,
            LiveViewMode::Focused,
            &prefs,
            72,
            16,
        );
        assert!(grown_rows
            .iter()
            .any(|row| row.contains("workflow line 000")));
        assert!(!grown_rows
            .iter()
            .any(|row| row.contains("workflow line 319")));
    }

    #[test]
    fn rebuild_workflow_state_replays_completed_linear_transcript_history() {
        let dir = tempdir().unwrap();
        let transcript = dir.path().join("step.jsonl");
        let step_results = dir.path().join("step_results.jsonl");
        let run_started = Utc::now();
        write_transcript(
            &transcript,
            &[
                TxEvent::RunStart {
                    run_id: "run_linear".into(),
                    workspace_id: "ws".into(),
                    agent: "builder".into(),
                    provider: "anthropic".into(),
                    model: "claude-sonnet-4-6".into(),
                    started_at: run_started,
                    mode: rupu_transcript::RunMode::Readonly,
                    schema: None,
                    system_prompt: None,
                    codename: None,
                    customer: None,
                    launch_skills: Vec::new(),
                    launch_preload_skills: Vec::new(),
                    launch_args: Vec::new(),
                },
                TxEvent::AssistantMessage {
                    content: "Summarized the implementation plan.".into(),
                    thinking: None,
                },
                TxEvent::RunComplete {
                    run_id: "run_linear".into(),
                    status: rupu_transcript::RunStatus::Ok,
                    total_tokens: 321,
                    duration_ms: 1200,
                    error: None,
                    outcome: None,
                },
            ],
        );
        let record = StepResultRecord {
            run_outcome: None,
            step_id: "understand".into(),
            run_id: "run_linear".into(),
            transcript_path: transcript,
            output: "Summarized the implementation plan.".into(),
            success: true,
            skipped: false,
            rendered_prompt: "Read the repo".into(),
            kind: StepKind::Linear,
            items: Vec::new(),
            findings: Vec::new(),
            iterations: 0,
            resolved: true,
            finished_at: Utc::now(),
            loop_iteration: None,
            host: None,
            codename: None,
            cause: None,
            error: None,
            started_at: None,
        };
        std::fs::write(
            &step_results,
            format!("{}\n", serde_json::to_string(&record).unwrap()),
        )
        .unwrap();

        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let state = rebuild_workflow_interactive_state(
            &sample_run_record(),
            &step_results,
            0,
            LiveViewMode::Focused,
            &prefs,
            None,
        );
        assert!(state
            .lines
            .iter()
            .any(|line| line.text.contains("understand")));
        assert!(state
            .lines
            .iter()
            .any(|line| line.text.contains("assistant output")));
    }

    #[test]
    fn retained_dispatch_child_lines_focused_emit_tree_summary() {
        let dir = tempdir().unwrap();
        let transcript = dir.path().join("child.jsonl");
        write_transcript(
            &transcript,
            &[
                TxEvent::AssistantMessage {
                    content: "Investigated the target repo.".into(),
                    thinking: None,
                },
                TxEvent::RunComplete {
                    run_id: "sub_1".into(),
                    status: rupu_transcript::RunStatus::Ok,
                    total_tokens: 42,
                    duration_ms: 250,
                    error: None,
                    outcome: None,
                },
            ],
        );
        let output = serde_json::json!({
            "ok": true,
            "transcript_path": transcript,
            "tokens_used": 42,
            "duration_ms": 250,
        });
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let lines = retained_dispatch_child_lines(
            "repo-investigator",
            &output.to_string(),
            None,
            &prefs,
            LiveViewMode::Focused,
            1,
        );
        assert!(lines
            .iter()
            .any(|line| line.kind == WorkflowViewLineKind::TreeItem));
        assert!(lines
            .iter()
            .any(|line| line.text.contains("assistant output")));
    }

    #[test]
    fn workflow_transcript_event_lines_full_keeps_more_assistant_text_than_focused() {
        let event = TxEvent::AssistantMessage {
            content: "This is a longer workflow assistant response that should stay fuller in full mode while focused mode truncates it.".into(),
            thinking: None,
        };
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let focused =
            workflow_transcript_event_lines(&event, LiveViewMode::Focused, &focused_prefs);
        let full = workflow_transcript_event_lines(&event, LiveViewMode::Full, &full_prefs);
        assert_eq!(focused.len(), 1);
        assert!(!full.is_empty());
        assert!(full.len() >= focused.len());
    }

    #[test]
    fn workflow_transcript_event_lines_thinking_full_body_and_redacted_marker() {
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let long = "x".repeat(300);
        let ev = TxEvent::Thinking {
            text: Some(long.clone()),
            provider: "anthropic".into(),
            model: "m".into(),
            raw: serde_json::json!({}),
        };
        let full = workflow_transcript_event_lines(&ev, LiveViewMode::Full, &full_prefs);
        let joined: String = full.iter().map(|l| l.text.as_str()).collect();
        assert!(joined.contains(&long));

        let focused = workflow_transcript_event_lines(&ev, LiveViewMode::Focused, &focused_prefs);
        assert_eq!(focused.len(), 1);
        assert!(focused[0].text.len() < 300);

        let redacted = TxEvent::Thinking {
            text: None,
            provider: "anthropic".into(),
            model: "m".into(),
            raw: serde_json::json!({}),
        };
        let lines = workflow_transcript_event_lines(&redacted, LiveViewMode::Full, &full_prefs);
        assert!(lines[0].text.contains("redacted reasoning"));
    }

    #[test]
    fn workflow_transcript_event_lines_v2_rows_exist_for_every_new_variant() {
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let cases: Vec<TxEvent> = vec![
            TxEvent::UserMessage {
                content: "do it".into(),
            },
            TxEvent::Seed {
                message_count: 4,
                sha256: "abc".into(),
                source_transcript: None,
                messages: Some(serde_json::json!([])),
            },
            TxEvent::Notice {
                kind: "context_trim".into(),
                message: "trimmed".into(),
            },
            TxEvent::Compaction {
                seq: 1,
                summarized_messages: 8,
                backup_path: "/b".into(),
                messages: serde_json::json!([]),
            },
            TxEvent::Outcome {
                turn_idx: 1,
                outcome: rupu_transcript::OutcomeRecord {
                    id: "oc_1".into(),
                    class: "refusal".into(),
                    severity: rupu_transcript::Severity::Error,
                    title: "refused · cyber".into(),
                    detail: Some("Declined for this example.".into()),
                    error_class: None,
                    wire: serde_json::Value::Null,
                },
            },
            TxEvent::Recovery {
                outcome_id: "oc_1".into(),
                rung: 1,
                action: rupu_transcript::RecoveryAction::FellBack,
                attempt: None,
                budget: None,
                provider: Some("anthropic".into()),
                model: Some("claude-opus-4-8".into()),
                reason: None,
                merge_into_previous: false,
                continues_output: false,
            },
            TxEvent::AssistantBlock {
                block: serde_json::json!({
                    "type": "fallback", "from_model": "model-a", "to_model": "model-b"
                }),
                abandoned: false,
            },
            TxEvent::Unknown {
                tag: "future_event".into(),
                data: serde_json::Value::Null,
            },
            TxEvent::SkillIndex {
                skills: vec![rupu_transcript::SkillIndexEntry {
                    name: "pdf".into(),
                    layer: "global".into(),
                    stamp: "ab".repeat(32),
                    preload: true,
                    indexed: false,
                    reason: "agent".into(),
                    shipped: false,
                }],
            },
            TxEvent::SkillLoad {
                name: "pdf".into(),
                layer: "global".into(),
                content_hash: "cd".repeat(32),
                base_dir: "/h/skills/pdf".into(),
                via: "model".into(),
            },
        ];
        for ev in &cases {
            assert!(
                !workflow_transcript_event_lines(ev, LiveViewMode::Compact, &prefs).is_empty(),
                "no row for {ev:?} — silent drop"
            );
        }
        // The rows carry the text an operator needs, not just a placeholder.
        let rows = |ev: &TxEvent| -> String {
            workflow_transcript_event_lines(ev, LiveViewMode::Compact, &prefs)
                .iter()
                .map(|l| l.text.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let find = |needle: &str| cases.iter().any(|ev| rows(ev).contains(needle));
        assert!(find("refused · cyber"));
        assert!(find("fell back to anthropic/claude-opus-4-8"));
        assert!(find("served by fallback · model-a → model-b"));
        assert!(find("unrecognized event · future_event"));
        assert!(find("1 skill: pdf (preloaded)"));
        assert!(find("loaded skill pdf (cdcdcdcdcdcd) via model"));
        assert!(workflow_transcript_event_lines(
            &TxEvent::ThinkingDelta {
                content: "c".into()
            },
            LiveViewMode::Full,
            &prefs,
        )
        .is_empty());
    }

    #[test]
    fn workflow_transcript_event_lines_compact_keeps_assistant_body() {
        let event = TxEvent::AssistantMessage {
            content: "## Findings\n\n- one\n- two".into(),
            thinking: None,
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let compact = workflow_transcript_event_lines(&event, LiveViewMode::Compact, &prefs);
        assert!(!compact.is_empty());
        assert!(compact[0].text.contains("assistant output"));
        assert!(compact.len() > 1);
    }

    #[test]
    fn workflow_transcript_event_lines_full_expands_json_tool_results() {
        let event = TxEvent::ToolResult {
            call_id: "call_123".into(),
            output: "{\"status\":\"ok\",\"items\":[1,2]}".into(),
            error: None,
            duration_ms: 7,
            structured: None,
        };
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let focused =
            workflow_transcript_event_lines(&event, LiveViewMode::Focused, &focused_prefs);
        let full = workflow_transcript_event_lines(&event, LiveViewMode::Full, &full_prefs);
        assert_eq!(focused.len(), 1);
        assert!(full.len() > 1);
        assert!(full[0].text.contains("json payload"));
    }

    #[test]
    fn workflow_transcript_event_lines_compact_previews_tool_result_payload() {
        let event = TxEvent::ToolResult {
            call_id: "call_123".into(),
            output: "line1\nline2\nline3\nline4\nline5\nline6\n".into(),
            error: None,
            duration_ms: 7,
            structured: None,
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let compact = workflow_transcript_event_lines(&event, LiveViewMode::Compact, &prefs);
        assert!(compact.len() > 1);
        assert!(compact[0].text.contains("tool result"));
        assert!(compact.iter().any(|line| line.text.contains("line1")));
    }

    #[test]
    fn workflow_transcript_event_lines_focused_summarizes_read_file_tool_call() {
        let event = TxEvent::ToolCall {
            call_id: "call_123".into(),
            tool: "read_file".into(),
            input: serde_json::json!({"path": ".git/logs/refs/heads/storefront/issue-19"}),
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let lines = workflow_transcript_event_lines(&event, LiveViewMode::Focused, &prefs);
        assert_eq!(lines.len(), 1);
        assert!(lines[0]
            .text
            .contains(".git/logs/refs/heads/storefront/issue-19"));
        assert!(!lines[0].text.contains("{\"path\""));
    }

    #[test]
    fn workflow_transcript_event_lines_full_expands_tool_call_payload() {
        let event = TxEvent::ToolCall {
            call_id: "call_123".into(),
            tool: "read_file".into(),
            input: serde_json::json!({"path": ".git/logs/refs/heads/storefront/issue-19"}),
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let lines = workflow_transcript_event_lines(&event, LiveViewMode::Full, &prefs);
        assert!(lines.len() > 1);
        assert!(lines[0]
            .text
            .contains(".git/logs/refs/heads/storefront/issue-19"));
        assert!(lines.iter().skip(1).any(|line| line.text.contains("path:")));
    }

    #[test]
    fn append_step_result_lines_full_expands_fanout_child_transcript() {
        let dir = tempdir().unwrap();
        let transcript_path = dir.path().join("child.jsonl");
        let events = vec![
            TxEvent::RunStart {
                run_id: "run_child".into(),
                workspace_id: "ws".into(),
                agent: "child-agent".into(),
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                started_at: Utc::now(),
                mode: rupu_transcript::RunMode::Readonly,
                schema: None,
                system_prompt: None,
                codename: None,
                customer: None,
                launch_skills: Vec::new(),
                launch_preload_skills: Vec::new(),
                launch_args: Vec::new(),
            },
            TxEvent::AssistantMessage {
                content: "## Child output\n\n- item one\n- item two".into(),
                thinking: None,
            },
            TxEvent::RunComplete {
                run_id: "run_child".into(),
                status: rupu_transcript::RunStatus::Ok,
                total_tokens: 42,
                duration_ms: 1000,
                error: None,
                outcome: None,
            },
        ];
        let body = events
            .into_iter()
            .map(|event| serde_json::to_string(&event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&transcript_path, format!("{body}\n")).unwrap();

        let rec = StepResultRecord {
            run_outcome: None,
            step_id: "review_each".into(),
            run_id: "run_parent".into(),
            transcript_path: PathBuf::new(),
            output: String::new(),
            success: true,
            skipped: false,
            rendered_prompt: String::new(),
            kind: StepKind::ForEach,
            items: vec![ItemResultRecord {
                index: 0,
                item: serde_json::json!("README.md"),
                sub_id: "iter-1".into(),
                rendered_prompt: String::new(),
                run_id: "run_child".into(),
                transcript_path,
                output: String::new(),
                success: true,
                is_fixer: false,
                codename: None,
                cause: None,
                error: None,
            }],
            findings: Vec::new(),
            iterations: 0,
            resolved: true,
            finished_at: Utc::now(),
            loop_iteration: None,
            host: None,
            codename: None,
            cause: None,
            error: None,
            started_at: None,
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let mut state = WorkflowInteractiveState::new(0);
        append_step_result_lines(&mut state, &rec, LiveViewMode::Full, &prefs);
        assert!(state
            .lines
            .iter()
            .any(|line| line.text.contains("iter[1] · README.md")));
        assert!(state
            .lines
            .iter()
            .any(|line| line.text.contains("assistant output")));
        assert!(state.lines.iter().any(|line| line.indent >= 2));
        let rendered = render_workflow_event_rows(&mut state, 120, 20);
        assert!(rendered.iter().any(|row| row.contains("├─")));
    }

    #[test]
    fn focused_workflow_screen_uses_timeline_graph_not_separate_block() {
        let mut record = sample_run_record();
        record.active_step_id = Some("review_panel".into());
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = WorkflowInteractiveState::new(0);
        state.push_tree_item(
            UiStatus::Working,
            0,
            retained_tree_item_text(UiStatus::Working, "review_panel", "panel · 2 panelists"),
        );
        state.push_view_line(WorkflowViewLine {
            status: UiStatus::Active,
            text: retained_workflow_event_line(
                UiStatus::Active,
                "assistant output",
                "reviewing README.md and docs/using-rupu.md",
            ),
            continuation: false,
            indent: 1,
            kind: WorkflowViewLineKind::Event,
        });
        let rows = build_workflow_screen_rows_for_size(
            "demo",
            &record,
            &mut state,
            LiveViewMode::Focused,
            &prefs,
            80,
            20,
        );
        assert!(rows.iter().any(|row| row.contains("review_panel")));
        assert!(!rows
            .iter()
            .any(|row| row.contains("workflow topology with live step state")));
        assert!(rows.iter().any(|row| row.contains("├─")));
        assert!(rows.iter().any(|row| row.contains("assistant output")));
    }

    #[test]
    fn retained_dispatch_child_lines_full_replay_child_transcript() {
        let dir = tempdir().unwrap();
        let transcript_path = dir.path().join("dispatch-child.jsonl");
        let events = vec![
            TxEvent::RunStart {
                run_id: "run_child".into(),
                workspace_id: "ws".into(),
                agent: "reviewer".into(),
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                started_at: Utc::now(),
                mode: rupu_transcript::RunMode::Readonly,
                schema: None,
                system_prompt: None,
                codename: None,
                customer: None,
                launch_skills: Vec::new(),
                launch_preload_skills: Vec::new(),
                launch_args: Vec::new(),
            },
            TxEvent::AssistantMessage {
                content: "## Reviewer output\n\n- looks good".into(),
                thinking: None,
            },
            TxEvent::RunComplete {
                run_id: "run_child".into(),
                status: rupu_transcript::RunStatus::Ok,
                total_tokens: 21,
                duration_ms: 800,
                error: None,
                outcome: None,
            },
        ];
        let mut body = String::new();
        for event in &events {
            body.push_str(&serde_json::to_string(event).unwrap());
            body.push('\n');
        }
        std::fs::write(&transcript_path, body).unwrap();

        let output = serde_json::json!({
            "ok": true,
            "agent": "reviewer",
            "output": "looks good",
            "findings": [],
            "tokens_used": 21,
            "duration_ms": 800,
            "transcript_path": transcript_path.display().to_string(),
            "sub_run_id": "sub_TEST"
        });
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let lines = retained_dispatch_child_lines(
            "reviewer",
            &output.to_string(),
            None,
            &prefs,
            LiveViewMode::Full,
            0,
        );
        assert!(lines.iter().any(|line| line.text.contains("reviewer")));
        assert!(lines
            .iter()
            .any(|line| line.text.contains("assistant output")));
        assert!(lines.iter().any(|line| line.indent >= 1));
    }
}

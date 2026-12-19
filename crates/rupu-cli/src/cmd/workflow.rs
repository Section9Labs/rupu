//! `rupu workflow list | show | run`.
//!
//! Lists workflows from `<global>/workflows/*.yaml` and (if any)
//! `<project>/.rupu/workflows/*.yaml`; project entries shadow global by
//! filename. `show` renders a retained definition snapshot for human
//! output (or structured JSON for automation). `run` parses the workflow,
//! builds a [`StepFactory`] that wires real providers via
//! [`rupu_runtime::provider_factory::build_for_provider`], and dispatches
//! [`rupu_orchestrator::run_workflow`].
//!
//! The factory carries a clone of the parsed [`Workflow`] so each
//! step's `agent:` field is honored (no hardcoded agent name).

use crate::cmd::completers::workflow_names;
use crate::cmd::ui::LiveViewMode;
use crate::fleet_unit_dispatcher::build_dispatcher_if_needed;
use crate::output::formats::OutputFormat;
use crate::output::palette::{self, Status as UiStatus, BRAND, DIM};
use crate::output::printer::{visible_len, wrap_with_ansi};
use crate::output::report::{self, CollectionOutput, DetailOutput, EventOutput};
use crate::paths;
use anyhow::Context;
use clap::Subcommand;
use clap_complete::ArgValueCompleter;
use rupu_agent::load_agents as load_agent_specs;
use rupu_app_canvas::{render_rows as render_graph_rows, GraphCell, NodeStatus};
use rupu_orchestrator::runner::{run_workflow, OrchestratorRunOpts, RunStepPolicy};
use rupu_orchestrator::runs::{CancelError, CancelOutcome, PauseError};
use rupu_orchestrator::RunWorkflowError;
use rupu_runtime::{
    ArtifactKind, ArtifactManifest, ArtifactRef, AutoflowEnvelope, ExecutionBackend,
    ExecutionRequest, PreparedRun, RepoBinding, RunContext, RunCorrelation, RunEnvelope, RunKind,
    RunResult, RunResultStatus, RunTrigger, RunTriggerSource, WorkerRequest, WorkflowBinding,
};
use rupu_workspace::{WorkerKind, WorkerRecord, WorkerStore};
use sha2::{Digest, Sha256};

/// Convert a typed `RunWorkflowError` to `anyhow::Error`. Input
/// validation variants get a Cargo-style YAML snippet pointing at
/// the offending declaration; everything else falls through to the
/// typed error's `Display`. Path + body must point at the workflow
/// the runner just rejected — that's what the snippet renders.
fn to_anyhow_with_input_snippet(
    e: RunWorkflowError,
    path: &std::path::Path,
    body: &str,
) -> anyhow::Error {
    let formatted = crate::output::yaml_snippet::render_input_error(&e, path, body);
    if formatted == e.to_string() {
        // Non-input variant — fall through to the standard conversion
        // so anyhow's source-chain integration remains intact.
        anyhow::Error::from(e)
    } else {
        anyhow::anyhow!("{formatted}")
    }
}
use rupu_orchestrator::runner::{OrchestratorRunResult, RunWorkflowError as RunWfErr};
use rupu_orchestrator::Workflow;
use serde::Serialize;

/// Is the live three-zone view (dashboard + git-graph spine + focus
/// feed) enabled? It is the DEFAULT for interactive runs: on whenever
/// stdout is a tty, UNLESS the caller opts out via `--plain` or the
/// `RUPU_LIVE_VIEW=0` / `false` escape hatch. Non-tty always falls back
/// to the line printer.
fn live_view_enabled(stdout_is_tty: bool, plain: bool) -> bool {
    if !stdout_is_tty || plain {
        return false;
    }
    // `RUPU_LIVE_VIEW` is now an OFF switch: any value other than
    // `0` / `false` leaves the (default-on) live view enabled.
    let env_off = std::env::var("RUPU_LIVE_VIEW")
        .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
        .unwrap_or(false);
    !env_off
}

/// Poll interval for the cooperative pause marker
/// ([`rupu_orchestrator::RunStore::pause_marker_path`]).
const PAUSE_MARKER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Spawn a lightweight task that watches a run's pause marker and trips
/// `token` when it appears.
///
/// This is the delivery mechanism that lets a *detached* `rupu workflow run
/// <id>` (or `resume`) subprocess honor a pause requested by another process
/// — `cp serve`'s `pause_run` writes the marker
/// ([`RunStore::set_pause_marker`](rupu_orchestrator::RunStore::set_pause_marker)),
/// and this poller flips the subprocess's
/// [`OrchestratorRunOpts::pause`](rupu_orchestrator::runner::OrchestratorRunOpts::pause)
/// token so the T2/T3 cooperative-pause machinery stops at the next safe
/// boundary. It checks once immediately (covering a pause requested before
/// the run started polling) and then every
/// [`PAUSE_MARKER_POLL_INTERVAL`] until the marker is seen; the caller
/// aborts the returned handle once the run finishes so the poller never
/// outlives its run.
pub(crate) fn spawn_pause_marker_poller(
    store: Arc<rupu_orchestrator::RunStore>,
    run_id: String,
    token: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if token.is_cancelled() {
                // Already paused/cancelled by another path; nothing to do.
                return;
            }
            if store.pause_marker_exists(&run_id) {
                token.cancel();
                return;
            }
            tokio::time::sleep(PAUSE_MARKER_POLL_INTERVAL).await;
        }
    })
}

/// Duplicate-execution guard for the resume path: returns the still-live
/// `runner_pid` (a reason to REFUSE resume) when a run's original process is
/// still running.
///
/// A cooperatively-`Paused` run whose process is still alive has NOT honored
/// the pause yet — the process clears `runner_pid` only once it stops at a
/// safe boundary. Re-launching now would spawn a SECOND process racing the
/// first over the same run dir (duplicate side effects). `own_pid` is excluded
/// so a run resumed in-process (whose `runner_pid` is us) is never mistaken
/// for a foreign live process. Returns `None` (not blocked) for a cleared
/// pid, our own pid, or a dead pid.
fn resume_blocked_by_live_runner(runner_pid: Option<u32>, own_pid: u32) -> Option<u32> {
    match runner_pid {
        Some(pid) if pid != own_pid && rupu_orchestrator::runs::pid_is_running(pid) => Some(pid),
        _ => None,
    }
}

/// True when the run stopped at an approval gate (not a cooperative pause):
/// the live view is then the operator's approval surface and must outlive the
/// runner, which has already returned.
fn parked_at_gate(result: &OrchestratorRunResult) -> bool {
    result
        .awaiting
        .as_ref()
        .is_some_and(|a| a.reason == rupu_orchestrator::PauseReason::Approval)
}

/// A gate decided from inside the live view (approve → resumed in-process,
/// reject → cleanup) leaves the first runner's result still saying
/// "awaiting". Clear that when the run record has moved on, so downstream
/// consumers (`RunOutcomeSummary::awaiting_step_id`, the issue summary
/// comment) never report a settled run as parked.
fn settle_awaiting(result: &mut OrchestratorRunResult, runs_dir: &Path) {
    let store = rupu_orchestrator::RunStore::new(runs_dir.to_path_buf());
    let moved_on = store
        .load(&result.run_id)
        .is_ok_and(|rec| rec.status != rupu_orchestrator::RunStatus::AwaitingApproval);
    if moved_on {
        result.awaiting = None;
    }
}

/// A panic out of a workflow runner: what it carried.
type RunnerPanic = Box<dyn std::any::Any + Send>;

/// A workflow root's own netflow — its SCM registry's and `action:` steps'
/// flows, teed into a coordinator's stream when it is a placed root —
/// finished BEFORE its record turns terminal, as `rupu run` finishes its
/// own: a coordinator pulls the stream once it sees a terminal `run.json`,
/// and a line written after that would be missing from a copy it calls
/// whole (spec 2026-10-14 remote netflow transport §N2). [`RootNetflow::arm`]
/// hands the runner the finish as a before-terminal hook
/// ([`rupu_orchestrator::RunStore::add_before_terminal`]: run once, before
/// the final terminal write, or at the end of a reject cleanup chain);
/// [`RootNetflow::finish_leftover`] does it here when the runner never did
/// (a pause, a run that failed before it started).
pub(crate) struct RootNetflow {
    store: Arc<rupu_orchestrator::RunStore>,
    run_id: String,
    slot: Arc<Mutex<Option<rupu_runtime::netflow::RunNetflow>>>,
}

impl RootNetflow {
    pub(crate) fn arm(
        store: Arc<rupu_orchestrator::RunStore>,
        run_id: &str,
        netflow: rupu_runtime::netflow::RunNetflow,
    ) -> Self {
        let slot = Arc::new(Mutex::new(Some(netflow)));
        let hooked = Arc::clone(&slot);
        store.add_before_terminal(
            run_id,
            Box::new(move || Box::pin(async move { finish_root_netflow(&hooked).await })),
        );
        Self {
            store,
            run_id: run_id.to_string(),
            slot,
        }
    }

    /// After the runner returned: finish the root's netflow unless the
    /// runner already did, and drop the hooks still registered for the run
    /// — nothing in this process ends it any more.
    pub(crate) async fn finish_leftover(self) {
        drop(self.store.take_before_terminal(&self.run_id));
        finish_root_netflow(&self.slot).await;
    }
}

/// Finish the netflow in `slot`, once: the first of the runner's hook and
/// the launcher's leftover pass takes it.
async fn finish_root_netflow(slot: &Mutex<Option<rupu_runtime::netflow::RunNetflow>>) {
    let taken = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(netflow) = taken {
        netflow.finish().await;
    }
}

/// `run_workflow(opts)` for a caller that watches the run's status on disk
/// to know when it is over — the attach printers return only on a parked or
/// terminal status, the live view tails the run's events, the CP lists it —
/// with a panic in it caught: a runner that panics writes neither, so a
/// printer would wait on its `Running` forever (and `workflow run --plain`
/// with it), and the run would stay `Running` under a process that is still
/// alive, which no reaper ends. The panic finalizes `run_id` `Failed` first
/// ([`RunStore::fail_in_flight`]: a cancel that landed, a gate the run
/// parked at, or a runner that took the run since is kept), then comes back
/// as the `Err`.
///
/// [`RunStore::fail_in_flight`]: rupu_orchestrator::RunStore::fail_in_flight
async fn run_workflow_catching_panic(
    opts: OrchestratorRunOpts,
    run_id: &str,
) -> Result<Result<OrchestratorRunResult, RunWfErr>, RunnerPanic> {
    use futures_util::FutureExt as _;
    let store = opts.run_store.clone();
    // Boxed: the run future is too large for a small (test) thread stack.
    let panic = match std::panic::AssertUnwindSafe(Box::pin(run_workflow(opts)))
        .catch_unwind()
        .await
    {
        Ok(result) => return Ok(result),
        Err(panic) => panic,
    };
    if let Some(store) = store {
        let error = format!("workflow runner panicked: {}", panic_message(&*panic));
        let id = run_id.to_string();
        match store
            .blocking(move |s| s.fail_in_flight(&id, &error, chrono::Utc::now()))
            .await
        {
            Ok(true) => {
                tracing::warn!(run_id = %run_id, "workflow runner panicked; the run is marked failed");
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(run_id = %run_id, error = %e, "workflow runner panicked; could not mark the run failed");
            }
        }
    }
    Err(panic)
}

/// `tokio::spawn(run_workflow(opts))` through
/// [`run_workflow_catching_panic`]: a panic finalizes the run `Failed`, then
/// unwinds on, so the join still reports it.
fn spawn_runner(
    opts: OrchestratorRunOpts,
    run_id: String,
) -> tokio::task::JoinHandle<Result<OrchestratorRunResult, RunWfErr>> {
    tokio::spawn(async move {
        match run_workflow_catching_panic(opts, &run_id).await {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// The message a panic carried: its `&str` or `String` payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a payload that is not a string")
}

/// Drive `run_workflow(opts)` while painting the live view in a sibling task,
/// returning the workflow result. The view tails `events.jsonl` + the run's
/// transcripts and stops when the run reaches a terminal state. Shared by
/// `run` and `resume_run`.
///
/// A run that parks at an approval gate is the exception: the runner returns
/// at the park, but the view stays up as the approval surface (`a` / `r`
/// decide the gate in-view, `q` leaves) until the operator is done — it is
/// awaited, not given a 300 ms grace.
async fn run_workflow_with_live_view(
    opts: OrchestratorRunOpts,
    view_workflow: Workflow,
    runs_dir: PathBuf,
    run_id: String,
    pricing: rupu_config::PricingConfig,
) -> Result<OrchestratorRunResult, RunWfErr> {
    let settle_dir = runs_dir.clone();
    let runner_task = spawn_runner(opts, run_id.clone());
    let mut view_task = tokio::spawn(async move {
        let _ =
            crate::output::live_run::run_live_view(view_workflow, runs_dir, run_id, pricing).await;
    });
    let mut result = match runner_task.await {
        Ok(r) => r,
        Err(e) => {
            // A panicked runner task is a hard failure; surface it as an
            // io error (the closest typed variant) so the caller's
            // existing error mapping applies. Await the aborted view so its
            // alternate-screen guard has restored the normal screen before the
            // caller prints the completion summary (same as the timeout branch
            // below).
            view_task.abort();
            let _ = view_task.await;
            return Err(RunWfErr::Io(std::io::Error::other(format!(
                "workflow task panicked: {e}"
            ))));
        }
    };
    if matches!(&result, Ok(r) if parked_at_gate(r)) {
        // Parked at a gate: wait for the operator. The view returns on its
        // own (quit, or the decided run finishing) with the screen restored.
        let _ = (&mut view_task).await;
        if let Ok(r) = result.as_mut() {
            settle_awaiting(r, &settle_dir);
        }
        return result;
    }
    // Give the view a brief moment to paint the final frame, then stop it.
    // A view that has not exited by then is aborted AND awaited: dropping its
    // future drops the alternate-screen guard, so the normal screen is
    // guaranteed restored before the caller prints the completion summary.
    // Merely dropping the join handle would detach the task and leave the
    // alt-screen up while the summary was written into it.
    if tokio::time::timeout(std::time::Duration::from_millis(300), &mut view_task)
        .await
        .is_err()
    {
        view_task.abort();
        let _ = view_task.await;
    }
    result
}

/// Print the shared completion summary for a finished (or parked) run: one
/// truthful block built from the run dir via [`RunView::from_run_dir`] and
/// formatted by [`render_completion_summary`]. Callers invoke this exactly once,
/// AFTER the run's UI (alt-screen / retained view / line stream) has finished,
/// and only for interactive surfaces — never for cron / webhook / `run_by_*`
/// (no-UI) runs or shared-printer (autoflow) runs.
///
/// Returns `false` (printing nothing) when the run dir has no readable
/// `run.json` (e.g. a run that failed before persisting): `from_run_dir`
/// degrades to a view that still carries `run_id` (seeded up front) but has no
/// `workflow_name` (only the `run.json` overlay sets it), so `workflow_name`
/// is the degraded-view signal — `run_id` is never empty. A block built from
/// such a view would be blank, so it is never printed.
///
/// [`RunView::from_run_dir`]: crate::output::run_model::RunView::from_run_dir
/// [`render_completion_summary`]: crate::output::run_summary::render_completion_summary
fn print_completion_summary(
    runs_dir: &Path,
    run_id: &str,
    pricing: &rupu_config::PricingConfig,
) -> bool {
    let store = rupu_orchestrator::RunStore::new(runs_dir.to_path_buf());
    let view = crate::output::run_model::RunView::from_run_dir(&store, run_id, pricing);
    if view.workflow_name.is_empty() {
        return false;
    }
    let block = crate::output::run_summary::render_completion_summary(&view, chrono::Utc::now());
    // Leading blank line separates the block from the last UI/step line (the
    // retired terse `workflow_done` line used to supply one).
    print!("\n{block}");
    true
}
use std::collections::BTreeMap;
use std::io;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use tracing::warn;
use ulid::Ulid;

// Parsed once per process: `Run`'s size (its hidden `--launch-*` flags)
// costs nothing worth a box.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum Action {
    /// List all workflows (global + project).
    List,
    /// Inspect a workflow definition.
    Show {
        /// Workflow name (filename stem under `workflows/`).
        #[arg(add = ArgValueCompleter::new(workflow_names))]
        name: String,
        /// Human snapshot density (`focused` | `compact` | `full`).
        #[arg(long, value_enum, default_value_t = LiveViewMode::Full)]
        view: LiveViewMode,
        /// Disable colored output (also honored: `NO_COLOR` env var).
        #[arg(long)]
        no_color: bool,
        /// syntect theme name. Default: `base16-ocean.dark`.
        #[arg(long)]
        theme: Option<String>,
        /// Force pager. Default: page when stdout is a tty.
        #[arg(long, conflicts_with = "no_pager")]
        pager: bool,
        /// Disable pager.
        #[arg(long)]
        no_pager: bool,
    },
    /// Open a workflow file in `$VISUAL` / `$EDITOR`. Validates the
    /// YAML on save (warn-only).
    Edit {
        /// Workflow name (filename stem under `workflows/`).
        name: String,
        /// Force the project shadow (`.rupu/workflows/<name>.yaml`) or
        /// the global file (`<global>/workflows/<name>.yaml`). Default:
        /// prefer project if it exists, else global.
        #[arg(long, value_parser = ["global", "project"])]
        scope: Option<String>,
        /// Override the editor (e.g. `--editor "code --wait"`).
        /// Default: `$VISUAL` then `$EDITOR` then `vi`.
        #[arg(long)]
        editor: Option<String>,
    },
    /// Scaffold a new workflow YAML from a template, then open it for
    /// editing. Prompts interactively for scope and name when omitted.
    /// With `--describe`, a model drafts the definition before you review it.
    Create {
        /// Workflow name (no `.yaml` extension).
        name: Option<String>,
        /// Target scope (`global` or `project`). Prompts when omitted.
        #[arg(long, value_parser = ["global", "project"])]
        scope: Option<String>,
        /// Override the editor (e.g. `--editor "code --wait"`).
        #[arg(long)]
        editor: Option<String>,
        /// Natural-language description — a model drafts the workflow.
        #[arg(long)]
        describe: Option<String>,
        /// Provider for generation (default: first authenticated).
        #[arg(long)]
        gen_provider: Option<String>,
        /// Model for generation (default: provider's default).
        #[arg(long)]
        gen_model: Option<String>,
        /// Host to create on (only `local` available today).
        #[arg(long, default_value = "local")]
        host: String,
    },
    /// Run a workflow.
    Run {
        /// Workflow name (filename stem under `workflows/`). Omit when
        /// running from a file with `--file`.
        #[arg(
            required_unless_present = "file",
            conflicts_with = "file",
            add = ArgValueCompleter::new(workflow_names)
        )]
        name: Option<String>,
        /// Optional run-target: a repo, PR, or issue reference.
        ///
        /// Accepts repo (`github:owner/repo`, `gitlab:group/proj`), PR
        /// (`github:owner/repo#42`), or issue
        /// (`github:owner/repo/issues/42`). Repo / PR targets clone to
        /// a tmpdir for the run; issue targets pre-fetch the issue
        /// payload and bind it as `{{ issue.* }}` in step prompts.
        target: Option<String>,
        /// `KEY=VALUE` template inputs (repeatable).
        #[arg(long, value_parser = parse_kv)]
        input: Vec<(String, String)>,
        /// Override permission mode (`ask` | `bypass` | `readonly`).
        #[arg(long)]
        mode: Option<String>,
        /// Control live output density (`focused` | `full`).
        #[arg(long, value_enum)]
        view: Option<LiveViewMode>,
        /// Use the plain line printer instead of the live graph view.
        #[arg(long)]
        plain: bool,
        /// Pre-assign the run id (e.g. so a caller can reference the run before it starts).
        #[arg(long)]
        run_id: Option<String>,
        /// Engagement profile(s) for this run — the asset domain(s) every
        /// step's findings are validated against (e.g. `network`, `binary`,
        /// or a composite like `pentest`). Repeatable or comma-separated.
        /// Empty = the `code` path.
        #[arg(
            long = "engagement-profile",
            visible_alias = "engagement-profiles",
            value_name = "ID",
            value_delimiter = ','
        )]
        engagement_profiles: Vec<String>,
        /// Run as an agentiflow unit: the agentiflow run dir
        /// (`<global>/agentiflows/<id>`). Every step's findings and coverage
        /// then pool into the agentiflow's scope (the run dir's name)
        /// instead of the workflow's own. Set by an agentiflow lead when it
        /// launches a workflow unit; not for direct use. Needs
        /// `--fleet-participant`.
        #[arg(long, hide = true, value_name = "PATH", requires = "fleet_participant")]
        fleet_run_dir: Option<PathBuf>,
        /// This unit's participant id on the agentiflow board. Needs
        /// `--fleet-run-dir`. Workflow steps are findings-only (no board
        /// tools), so it only pairs with the run dir.
        #[arg(long, hide = true, value_name = "ID", requires = "fleet_run_dir")]
        fleet_participant: Option<String>,
        /// Run a workflow directly from a file path instead of resolving a
        /// name from the catalog. The workflow is not added to the catalog.
        #[arg(long, value_name = "PATH", conflicts_with = "target")]
        file: Option<PathBuf>,
        /// The catalog id the launching run looked `--file` up under: the
        /// run is named by it instead of the file's `name:`. Internal.
        #[arg(long, hide = true, value_name = "ID", requires = "file")]
        // Boxed, like `codename`: `Cmd`'s largest variant is this one.
        workflow_name: Option<Box<String>>,
        /// The run's codename, minted by the run that launched it: its steps
        /// are named under it. Internal.
        #[arg(
            long,
            hide = true,
            value_name = "CODENAME",
            value_parser = |s: &str| crate::cmd::run::parse_codename(s).map(Box::new)
        )]
        // Boxed: `Cmd`'s largest variant is already this one.
        codename: Option<Box<rupu_codename::Codename>>,
        /// Set when another run launched this one (`--launch-*`, hidden).
        #[command(flatten)]
        launch: crate::cmd::launch_link::LaunchLinkArgs,
    },
    /// List recent workflow runs from the persistent run-store
    /// (`<global>/runs/`). Newest first.
    Runs {
        /// Show only the N most recent runs.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Filter by status: `pending` / `running` / `completed` /
        /// `failed` / `awaiting_approval` / `rejected`.
        #[arg(long)]
        status: Option<String>,
        /// Filter by issue ref (full or shorthand). Matches the
        /// textual `RunRecord.issue_ref` persisted at run start.
        /// Accepts `<platform>:<owner>/<repo>/issues/<N>` (full),
        /// `<owner>/<repo>#<N>` (GitHub shorthand), or bare `<N>`
        /// (autodetects from cwd's git remote).
        #[arg(long)]
        issue: Option<String>,
        /// Disable colored output (also honored: `NO_COLOR` env,
        /// `[ui].color = "never"` in config).
        #[arg(long)]
        no_color: bool,
    },
    /// Inspect one persisted run: status, inputs, per-step
    /// transcript pointers.
    ShowRun {
        /// Full run id (`run_<ULID>`) as printed by
        /// `rupu workflow run`.
        run_id: String,
        /// Live view density for the retained snapshot.
        #[arg(long)]
        view: Option<LiveViewMode>,
        /// Disable colored output (also honored: `NO_COLOR` env,
        /// `[ui].color = \"never\"` in config).
        #[arg(long)]
        no_color: bool,
        /// Force pager. Default: page when stdout is a tty.
        #[arg(long, conflicts_with = "no_pager")]
        pager: bool,
        /// Disable pager.
        #[arg(long, conflicts_with = "pager")]
        no_pager: bool,
    },
    /// Approve a paused run and resume execution from the awaited
    /// step. The run must be in `awaiting_approval` status.
    Approve {
        /// Full run id (`run_<ULID>`) of the run awaiting approval.
        run_id: String,
        /// Override permission mode for the resumed run
        /// (`ask` | `bypass` | `readonly`).
        #[arg(long)]
        mode: Option<String>,
        /// Target a specific parked approval gate by step id — required once a run has more than one gate parked
        /// at once (a concurrent DAG run with several gates in the same
        /// batch-park wave). Omit for the legacy/single-gate case: the
        /// sole parked gate is approved exactly as before. Approving one
        /// gate of several leaves the others parked; the run stays
        /// `awaiting_approval` until every gate is resolved.
        #[arg(long)]
        gate: Option<String>,
        /// Override the recorded approver identity.
        /// Internal: this is how `cp serve`'s resume worker carries a
        /// web-initiated approve's true actor (e.g. `"web"`) across the
        /// process boundary — it reads the run's `resume_approver` marker
        /// and re-derives this flag when spawning `rupu workflow approve`.
        /// A direct operator invocation should omit it; the approver then
        /// defaults to the OS user running this process, exactly as
        /// before this flag existed.
        #[arg(long, hide = true)]
        approver: Option<String>,
    },
    /// Reject a paused run. Marks it `rejected`; no further steps
    /// dispatch.
    Reject {
        /// Full run id (`run_<ULID>`) of the run awaiting approval.
        run_id: String,
        /// Optional human-readable reason recorded in the run's
        /// `error_message`.
        #[arg(long)]
        reason: Option<String>,
        /// Target a specific parked approval gate by step id — same targeting rule as `approve --gate`. Rejecting
        /// one gate of several runs THAT gate's `on_reject` cleanup chain
        /// and leaves the others parked; the run flips to `rejected` only
        /// once every gate is resolved.
        #[arg(long)]
        gate: Option<String>,
    },
    /// Cancel a running workflow run.
    Cancel {
        /// Full run id (`run_<ULID>`) as printed by
        /// `rupu workflow run`.
        run_id: String,
    },
    /// Cooperatively pause a running workflow run at its next safe boundary,
    /// leaving it non-terminal and resumable via `rupu workflow resume`.
    // This is the primitive a remote transport (SSH) reaches over `ssh` the
    // same way it reaches `cancel`/`approve`/`reject` — see
    // `docs/superpowers/plans/2026-07-01-rupu-pause-resume-plan.md` Task 5.
    Pause {
        /// Full run id (`run_<ULID>`) as printed by
        /// `rupu workflow run`.
        run_id: String,
    },
    /// Resume a failed/cancelled run, re-running only the agent runs
    /// that didn't succeed. An agent run the interrupted process left
    /// mid-flight is picked up where it stopped (or its finished answer
    /// reused) rather than started over.
    Resume {
        /// Full run id (`run_<ULID>`) of the terminal run to resume.
        run_id: String,
        /// Override permission mode for the resumed run
        /// (`ask` | `bypass` | `readonly`).
        #[arg(long)]
        mode: Option<String>,
        /// Use the plain line printer instead of the live graph view.
        #[arg(long)]
        plain: bool,
        /// Resume only a run that has not finished. Internal: `cp serve`'s
        /// resume worker and gate sweep pass it when they spawn this
        /// command to serve a request made while the run was unfinished (a
        /// web resume of a pause, gate decisions recorded on a waiting
        /// run). A run that finished since — completed, failed, rejected,
        /// cancelled — is refused rather than retried: retrying a finished
        /// run is an operator's call, made without this flag.
        #[arg(long, hide = true)]
        if_unfinished: bool,
        /// Start every interrupted step and `for_each` unit over from its
        /// prompt instead of continuing it from its transcript.
        #[arg(long)]
        restart_interrupted: bool,
    },
    /// Archive a terminal run (move it out of the active list; reversible).
    ArchiveRun {
        /// Full run id (`run_<ULID>`).
        run_id: String,
    },
    /// Restore an archived run back to the active list.
    RestoreRun {
        /// Full run id (`run_<ULID>`).
        run_id: String,
    },
    /// Permanently delete a run and its transcripts. Requires `--force`.
    DeleteRun {
        /// Full run id (`run_<ULID>`).
        run_id: String,
        /// Confirm the permanent deletion (required). A run that has not
        /// finished is refused even with `--force`; cancel it first.
        #[arg(long)]
        force: bool,
    },
}

fn parse_kv(s: &str) -> Result<(String, String), String> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| format!("expected KEY=VALUE: {s}"))?;
    Ok((k.to_string(), v.to_string()))
}

pub async fn handle(
    action: Action,
    global_format: Option<OutputFormat>,
    absolute: bool,
    all_columns: bool,
) -> ExitCode {
    let result = match action {
        Action::List => list(global_format, absolute, all_columns).await,
        Action::Show {
            name,
            view,
            no_color,
            theme,
            pager,
            no_pager,
        } => {
            let pager_flag = if pager {
                Some(true)
            } else if no_pager {
                Some(false)
            } else {
                None
            };
            show(
                &name,
                Some(view),
                no_color,
                theme.as_deref(),
                pager_flag,
                global_format,
            )
            .await
        }
        Action::Edit {
            name,
            scope,
            editor,
        } => edit(&name, scope.as_deref(), editor.as_deref()).await,
        Action::Create {
            name,
            scope,
            editor,
            describe,
            gen_provider,
            gen_model,
            host,
        } => {
            create(
                name,
                scope,
                editor.as_deref(),
                describe,
                gen_provider,
                gen_model,
                &host,
            )
            .await
        }
        Action::Run {
            name,
            target,
            input,
            mode,
            view,
            plain,
            run_id,
            engagement_profiles,
            fleet_run_dir,
            // Paired with `fleet_run_dir` by clap; workflow steps carry no
            // board tools, so the id itself is not used here.
            fleet_participant: _,
            file,
            workflow_name,
            codename,
            launch,
        } => match FleetRunOverlay::from_flags(engagement_profiles, fleet_run_dir.as_deref()) {
            Ok(mut overlay) => {
                overlay.workflow_name = workflow_name.map(|n| *n);
                overlay.link = launch.link();
                overlay.codename = codename.map(|c| *c);
                run(
                    file.as_deref(),
                    name.as_deref(),
                    target.as_deref(),
                    input,
                    mode.as_deref(),
                    None,
                    view,
                    plain,
                    run_id,
                    overlay,
                )
                .await
            }
            Err(e) => Err(e),
        },
        Action::Runs {
            limit,
            status,
            issue,
            no_color,
        } => {
            runs(
                limit,
                status.as_deref(),
                issue.as_deref(),
                no_color,
                global_format,
                absolute,
                all_columns,
            )
            .await
        }
        Action::ShowRun {
            run_id,
            view,
            no_color,
            pager,
            no_pager,
        } => {
            let pager_flag = if pager {
                Some(true)
            } else if no_pager {
                Some(false)
            } else {
                None
            };
            show_run(&run_id, view, no_color, pager_flag, global_format).await
        }
        Action::Approve {
            run_id,
            mode,
            gate,
            approver,
        } => {
            approve(
                &run_id,
                mode.as_deref(),
                gate.as_deref(),
                approver.as_deref(),
            )
            .await
        }
        Action::Reject {
            run_id,
            reason,
            gate,
        } => reject(&run_id, reason.as_deref(), gate.as_deref()).await,
        Action::Cancel { run_id } => cancel(&run_id).await,
        Action::Pause { run_id } => pause(&run_id).await,
        Action::Resume {
            run_id,
            mode,
            plain,
            if_unfinished,
            restart_interrupted,
        } => {
            resume_run(
                &run_id,
                mode.as_deref(),
                plain,
                if_unfinished,
                restart_interrupted,
            )
            .await
        }
        Action::ArchiveRun { run_id } => archive_run(&run_id).await,
        Action::RestoreRun { run_id } => restore_run(&run_id).await,
        Action::DeleteRun { run_id, force } => delete_run(&run_id, force).await,
    };
    match result {
        Ok(()) => ExitCode::from(0),
        Err(e) => crate::output::diag::fail(e),
    }
}

pub fn ensure_output_format(action: &Action, format: OutputFormat) -> anyhow::Result<()> {
    let (command_name, supported) = match action {
        Action::List => ("workflow list", report::TABLE_JSON_CSV),
        Action::Show { .. } => ("workflow show", report::TABLE_JSON),
        Action::Runs { .. } => ("workflow runs", report::TABLE_JSON_CSV),
        Action::ShowRun { .. } => ("workflow show-run", report::PRETTY_TABLE_JSON),
        Action::Edit { .. } => ("workflow edit", report::TABLE_ONLY),
        Action::Create { .. } => ("workflow create", report::TABLE_ONLY),
        Action::Run { .. } => ("workflow run", report::TABLE_ONLY),
        Action::Approve { .. } => ("workflow approve", report::TABLE_ONLY),
        Action::Reject { .. } => ("workflow reject", report::TABLE_ONLY),
        Action::Cancel { .. } => ("workflow cancel", report::TABLE_ONLY),
        Action::Pause { .. } => ("workflow pause", report::TABLE_ONLY),
        Action::Resume { .. } => ("workflow resume", report::TABLE_ONLY),
        Action::ArchiveRun { .. } => ("workflow archive-run", report::TABLE_ONLY),
        Action::RestoreRun { .. } => ("workflow restore-run", report::TABLE_ONLY),
        Action::DeleteRun { .. } => ("workflow delete-run", report::TABLE_ONLY),
    };
    crate::output::formats::ensure_supported(command_name, format, supported)
}

#[derive(Serialize)]
struct WorkflowListRow {
    name: String,
    scope: String,
}

#[derive(Serialize)]
struct WorkflowRunsRow {
    run_id: String,
    status: String,
    started_at: String,
    duration_seconds: Option<i64>,
    expires_in_seconds: Option<i64>,
    total_tokens: u64,
    cost_usd: Option<f64>,
    workflow: String,
    /// Crew codename (stored, else derived for legacy runs).
    codename: String,
}

#[derive(Serialize)]
struct WorkflowListReport {
    kind: &'static str,
    version: u8,
    rows: Vec<WorkflowListRow>,
}

#[derive(Serialize)]
struct WorkflowRunsSummary {
    count: usize,
    limit: usize,
    status_filter: Option<String>,
    issue_filter: Option<String>,
}

#[derive(Serialize)]
struct WorkflowRunsReport {
    kind: &'static str,
    version: u8,
    rows: Vec<WorkflowRunsRow>,
    summary: WorkflowRunsSummary,
}

struct WorkflowListOutput {
    prefs: crate::cmd::ui::UiPrefs,
    report: WorkflowListReport,
    /// Enriched rows for the human table. Kept separate from
    /// `report.rows` (`WorkflowListRow`, `Serialize`) because that
    /// shape feeds `--format json` / `--format csv` and is frozen by
    /// contract — see `WorkflowListDisplayRow`.
    display_rows: Vec<WorkflowListDisplayRow>,
}

impl CollectionOutput for WorkflowListOutput {
    type JsonReport = WorkflowListReport;
    type CsvRow = WorkflowListRow;

    fn command_name(&self) -> &'static str {
        "workflow list"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.report.rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&["name", "scope"])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        println!(
            "{}",
            render_workflow_list_table(
                &self.display_rows,
                &self.prefs,
                self.prefs.render_opts(),
                chrono::Utc::now(),
            )
        );
        Ok(())
    }
}

/// One workflow's row in the HUMAN listing.
///
/// Deliberately separate from `WorkflowListRow`, which is `Serialize`
/// and feeds `--format json` / `--format csv`. That shape is frozen by
/// contract, so enrichment lives here and never touches it.
struct WorkflowListDisplayRow {
    name: String,
    scope: String,
    /// `None` when the workflow file could not be parsed.
    steps: Option<usize>,
    /// `None` when the workflow has no cron trigger.
    schedule: Option<String>,
    /// `(status, started_at)` of the most recent run, if any.
    last_run: Option<(String, chrono::DateTime<chrono::Utc>)>,
}

/// The fields of a run that the workflow listing needs.
///
/// An owned projection rather than a borrowed `RunRecord`, so the join
/// below is unit-testable without building full records — `RunStore`'s
/// only record builder is test-private to `rupu-orchestrator`.
struct LatestRun {
    workflow_name: String,
    status: String,
    started_at: chrono::DateTime<chrono::Utc>,
    // Not read by the display path today (the table shows status +
    // relative time only), but part of the projection's contract and
    // exercised directly by `latest_run_keeps_only_the_most_recent_per_workflow`.
    #[cfg_attr(not(test), allow(dead_code))]
    run_id: String,
}

/// Most recent run per workflow name.
///
/// Pure, and the reason the listing stays O(workflows + runs): the run
/// store is read ONCE by the caller and folded here. Reading it per row
/// would be O(workflows x runs), and `RunStore::list` deserializes every
/// `run.json`.
fn latest_run_by_workflow(runs: &[LatestRun]) -> std::collections::HashMap<&str, &LatestRun> {
    let mut out: std::collections::HashMap<&str, &LatestRun> = std::collections::HashMap::new();
    for run in runs {
        out.entry(run.workflow_name.as_str())
            .and_modify(|existing| {
                if run.started_at > existing.started_at {
                    *existing = run;
                }
            })
            .or_insert(run);
    }
    out
}

/// Build the `workflow list` table's `EntityTable`. Split out of
/// `render_workflow_list_table` so tests can force a narrow render width
/// (`EntityTable::render_at_width`) to exercise the NAME column's no-wrap
/// constraint under real squeeze pressure — `render_workflow_list_table`
/// itself only exposes the production `render` path, which picks up the
/// real terminal width and cannot be forced narrow in a test.
fn build_workflow_list_table<'a>(
    rows: &[WorkflowListDisplayRow],
    prefs: &'a crate::cmd::ui::UiPrefs,
    opts: crate::output::entity_table::RenderOpts,
    now: chrono::DateTime<chrono::Utc>,
) -> crate::output::entity_table::EntityTable<'a> {
    use crate::output::entity_table::{CellValue, EntityTable};

    let mut table = EntityTable::new(
        prefs,
        opts,
        vec!["NAME", "SCOPE", "STEPS", "LAST RUN", "SCHEDULE"],
    )
    .with_summary("workflow");

    for row in rows {
        table = table.row(vec![
            // A workflow name is an identifier the CLI accepts back
            // (`workflow show`/`run`/`runs --workflow`) — `CellValue::Name`
            // renders it verbatim but never lets it wrap, unlike a plain
            // `CellValue::Text` (I-1).
            CellValue::Name(row.name.clone()),
            CellValue::Status(row.scope.clone()),
            match row.steps {
                Some(n) => CellValue::Text(n.to_string()),
                None => CellValue::Missing,
            },
            match &row.last_run {
                // Glyph + status + age in one cell — the facts an
                // operator scans this column for ("did it run, and did
                // it work"). `CellValue::Status` is deliberately NOT
                // used here: its own glyph rendering would double up
                // against the one built explicitly below. Because this
                // is hand-built `Text` rather than `Timestamp`, it has
                // to honor `opts.absolute` itself — `EntityTable` only
                // does that switch automatically for `CellValue::Timestamp`.
                Some((status, at)) => CellValue::Text(format!(
                    "{} {} {}",
                    crate::output::tables::status_glyph(status)
                        .map(|g| g.to_string())
                        .unwrap_or_default(),
                    status,
                    if opts.absolute {
                        at.to_rfc3339()
                    } else {
                        crate::output::fmt::relative_time(*at, now)
                    },
                )),
                None => CellValue::Missing,
            },
            match &row.schedule {
                Some(s) => CellValue::Text(s.clone()),
                None => CellValue::Missing,
            },
        ]);
    }
    table
}

fn render_workflow_list_table(
    rows: &[WorkflowListDisplayRow],
    prefs: &crate::cmd::ui::UiPrefs,
    opts: crate::output::entity_table::RenderOpts,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    build_workflow_list_table(rows, prefs, opts, now).render(now)
}

struct WorkflowRunsOutput {
    prefs: crate::cmd::ui::UiPrefs,
    report: WorkflowRunsReport,
}

#[derive(Serialize)]
struct WorkflowShowItem {
    name: String,
    path: String,
    body: String,
}

#[derive(Serialize)]
struct WorkflowShowReport {
    kind: &'static str,
    version: u8,
    item: WorkflowShowItem,
}

struct WorkflowShowOutput {
    prefs: crate::cmd::ui::UiPrefs,
    view_mode: LiveViewMode,
    report: WorkflowShowReport,
}

#[derive(Serialize)]
struct WorkflowShowRunStepItem {
    label: String,
    status: String,
    transcript_path: String,
}

#[derive(Serialize)]
struct WorkflowShowRunStep {
    step_id: String,
    status: String,
    transcript_path: String,
    items: Vec<WorkflowShowRunStepItem>,
}

#[derive(Serialize)]
struct WorkflowShowRunUsageRow {
    provider: String,
    model: String,
    agent: String,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    cost_usd: Option<f64>,
}

#[derive(Serialize)]
struct WorkflowShowRunUsageTotals {
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    cost_usd: Option<f64>,
}

#[derive(Serialize)]
struct WorkflowShowRunItem {
    run_id: String,
    workflow: String,
    status: String,
    workspace_id: String,
    workspace_path: String,
    started_at: String,
    finished_at: Option<String>,
    inputs: BTreeMap<String, String>,
    error: Option<String>,
    awaiting_step: Option<String>,
    awaiting_since: Option<String>,
    expires_at: Option<String>,
    steps: Vec<WorkflowShowRunStep>,
    /// `<step>: <message>` per `StepWarning` in the run's event log
    /// (`<step>[<unit index>]: <message>` when it is about one fan-out unit),
    /// in order (pretty output prints each prefixed with `⚠ `).
    warnings: Vec<String>,
    usage_rows: Vec<WorkflowShowRunUsageRow>,
    usage_totals: Option<WorkflowShowRunUsageTotals>,
}

#[derive(Serialize)]
struct WorkflowShowRunReport {
    kind: &'static str,
    version: u8,
    item: WorkflowShowRunItem,
}

struct WorkflowShowRunOutput {
    prefs: crate::cmd::ui::UiPrefs,
    view_mode: LiveViewMode,
    record: rupu_orchestrator::RunRecord,
    step_results_log: PathBuf,
    report: WorkflowShowRunReport,
}

impl CollectionOutput for WorkflowRunsOutput {
    type JsonReport = WorkflowRunsReport;
    type CsvRow = WorkflowRunsRow;

    fn command_name(&self) -> &'static str {
        "workflow runs"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.report.rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&[
            "run_id",
            "status",
            "started_at",
            "duration_seconds",
            "expires_in_seconds",
            "total_tokens",
            "cost_usd",
            "workflow",
            "codename",
        ])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        println!(
            "{}",
            render_workflow_runs_table(
                &self.report.rows,
                &self.prefs,
                self.prefs.render_opts(),
                chrono::Utc::now()
            )
        );
        Ok(())
    }
}

/// Build the `workflow runs` table. Split out of `render_table` so it
/// can be asserted directly instead of through captured stdout.
///
/// `now` is a parameter for deterministic tests; the caller passes
/// `Utc::now()`.
fn render_workflow_runs_table(
    rows: &[WorkflowRunsRow],
    prefs: &crate::cmd::ui::UiPrefs,
    opts: crate::output::entity_table::RenderOpts,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    use crate::output::entity_table::{CellValue, EntityTable};

    let mut table = EntityTable::new(
        prefs,
        opts,
        vec![
            "RUN ID", "NAME", "STATUS", "STARTED", "DURATION", "EXPIRES", "TOKENS", "COST",
            "WORKFLOW",
        ],
    )
    .with_summary("run");

    for row in rows {
        // `WorkflowRunsRow.started_at` is written (workflow.rs's `runs`
        // builder) as `run.started_at.format("%Y-%m-%d %H:%M:%S")` — the
        // source `DateTime<Utc>` stringified without an offset. Try that
        // exact format first (interpreting the naive result as UTC is
        // correct, not a guess: the source value already was UTC before
        // stringifying). RFC3339 is a second chance for any other writer
        // of this field. A value matching neither must not hide the run.
        let started = chrono::NaiveDateTime::parse_from_str(&row.started_at, "%Y-%m-%d %H:%M:%S")
            .map(|naive| CellValue::Timestamp(naive.and_utc()))
            .or_else(|_| {
                chrono::DateTime::parse_from_rfc3339(&row.started_at)
                    .map(|ts| CellValue::Timestamp(ts.with_timezone(&chrono::Utc)))
            })
            .unwrap_or_else(|_| CellValue::Text(row.started_at.clone()));
        table = table.row(vec![
            CellValue::Id(row.run_id.clone()),
            CellValue::Name(row.codename.clone()),
            CellValue::Status(row.status.clone()),
            started,
            match row.duration_seconds {
                Some(s) => CellValue::Text(format!("{s}s")),
                // Pre-task `render_table` (parent commit 6c312895) printed
                // this exact label for a run with no `finished_at` yet
                // (running / awaiting). `CellValue::Missing` would both
                // regress that to an em dash AND make DURATION eligible
                // for empty-column suppression, dropping the column
                // outright on an all-`--status running` listing.
                None => CellValue::Text("(in flight)".to_string()),
            },
            // seconds-until, not a point in time
            match row.expires_in_seconds {
                Some(s) => CellValue::Text(crate::output::tables::format_seconds(s)),
                None => CellValue::Missing,
            },
            CellValue::Text(crate::output::fmt::format_token_compact(row.total_tokens)),
            match row.cost_usd {
                Some(c) => CellValue::Text(format!("${c:.4}")),
                // `None` means *not computable* (no usage rows, or no
                // `[pricing]` configured) — not "this run has no cost
                // dimension". `CellValue::Missing` would make COST
                // suppression-eligible, so a user with no pricing
                // configured would lose the column on every single
                // invocation (I-2).
                //
                // Parent commit 7ea8904c rendered a plain em dash
                // (`"—".to_string()`) for this same `None` case, via
                // direct `comfy_table` construction that had no
                // suppression logic to defeat. Reusing that literal
                // string here would NOT fix the bug: `CellValue::Text`'s
                // `is_empty()` treats the exact string "—" as empty too
                // (see `entity_table.rs`'s `is_empty_distinguishes_missing_from_present`
                // test), specifically so a hand-built cell that merely
                // *looks like* Missing still suppresses like Missing. So
                // an em dash here would still vanish under an
                // all-`None` filter — the exact bug this fixes. `"n/a"`
                // is a stable, non-empty, non-"—" label instead.
                None => CellValue::Text("n/a".to_string()),
            },
            CellValue::Text(row.workflow.clone()),
        ]);
    }
    table.render(now)
}

impl DetailOutput for WorkflowShowOutput {
    type JsonReport = WorkflowShowReport;

    fn command_name(&self) -> &'static str {
        "workflow show"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn render_human(&self) -> anyhow::Result<()> {
        let width = crossterm::terminal::size()
            .map(|(value, _)| value.max(40) as usize)
            .unwrap_or(100);
        let rendered =
            render_workflow_show_snapshot(&self.report.item, self.view_mode, &self.prefs, width);
        crate::cmd::ui::paginate(&rendered, &self.prefs)
    }
}

impl EventOutput for WorkflowShowRunOutput {
    type JsonReport = WorkflowShowRunReport;
    type JsonlRow = serde_json::Value;

    fn command_name(&self) -> &'static str {
        "workflow show-run"
    }

    fn supported_formats(&self) -> &'static [OutputFormat] {
        report::PRETTY_TABLE_JSON
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn render_pretty(&self) -> anyhow::Result<()> {
        render_pretty_workflow_run(
            &self.record,
            &self.step_results_log,
            &self.report.item.warnings,
            &self.report.item.usage_rows,
            self.report.item.usage_totals.as_ref(),
            &self.prefs,
            self.view_mode,
        )
    }
}

fn render_pretty_workflow_run(
    record: &rupu_orchestrator::RunRecord,
    step_results_log: &Path,
    warnings: &[String],
    usage_rows: &[WorkflowShowRunUsageRow],
    usage_totals: Option<&WorkflowShowRunUsageTotals>,
    prefs: &crate::cmd::ui::UiPrefs,
    view_mode: LiveViewMode,
) -> anyhow::Result<()> {
    let width = crossterm::terminal::size()
        .map(|(value, _)| value.max(40) as usize)
        .unwrap_or(100);
    let mut body = crate::output::workflow_printer::render_workflow_snapshot_body(
        &record.workflow_name,
        record,
        step_results_log,
        view_mode,
        prefs,
        width,
    );
    // The same `⚠ <step>: <message>` lines the completion summary prints.
    if !warnings.is_empty() {
        body.push_str("\n\n");
        body.push_str(&crate::output::run_summary::format_warnings(warnings).join("\n"));
    }
    let usage_block = render_workflow_usage_block(usage_rows, usage_totals);
    if !usage_block.is_empty() {
        body.push_str("\n\n");
        body.push_str(&usage_block);
    }
    body.push('\n');
    crate::cmd::ui::paginate(&body, prefs)
}

fn render_workflow_usage_block(
    usage_rows: &[WorkflowShowRunUsageRow],
    usage_totals: Option<&WorkflowShowRunUsageTotals>,
) -> String {
    if usage_rows.is_empty() {
        return String::new();
    }

    let mut lines = vec![styled_usage_line(
        UiStatus::Active,
        "usage",
        "provider/model/agent usage",
    )];
    let mut table = crate::output::tables::new_table();
    table.set_header(vec![
        "PROVIDER", "MODEL", "AGENT", "INPUT", "OUTPUT", "CACHED", "COST",
    ]);
    for row in usage_rows {
        table.add_row(vec![
            comfy_table::Cell::new(&row.provider),
            comfy_table::Cell::new(&row.model),
            comfy_table::Cell::new(&row.agent),
            comfy_table::Cell::new(row.input_tokens),
            comfy_table::Cell::new(row.output_tokens),
            comfy_table::Cell::new(row.cached_tokens),
            comfy_table::Cell::new(
                row.cost_usd
                    .map(|value| format!("${value:.4}"))
                    .unwrap_or_else(|| "—".into()),
            ),
        ]);
    }
    if let Some(totals) = usage_totals {
        table.add_row(vec![
            comfy_table::Cell::new("total"),
            comfy_table::Cell::new("—"),
            comfy_table::Cell::new("—"),
            comfy_table::Cell::new(totals.input_tokens),
            comfy_table::Cell::new(totals.output_tokens),
            comfy_table::Cell::new(totals.cached_tokens),
            comfy_table::Cell::new(
                totals
                    .cost_usd
                    .map(|value| format!("${value:.4}"))
                    .unwrap_or_else(|| "—".into()),
            ),
        ]);
    }
    lines.extend(table.to_string().lines().map(|line| line.to_string()));
    lines.join("\n")
}

fn styled_usage_line(status: UiStatus, label: &str, detail: &str) -> String {
    let mut buf = String::new();
    let _ = crate::output::palette::write_bold_colored(&mut buf, label, status.color());
    let _ = crate::output::palette::write_colored(&mut buf, "  ", crate::output::palette::DIM);
    let _ = crate::output::palette::write_colored(&mut buf, detail, crate::output::palette::DIM);
    buf
}

async fn list(
    global_format: Option<OutputFormat>,
    absolute: bool,
    all_columns: bool,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;

    // (name, scope) — project shadows global by name. We collect into
    // a BTreeMap to dedupe before printing.
    let mut by_name: BTreeMap<String, String> = BTreeMap::new();
    push_yaml_names(&global.join("workflows"), "global", &mut by_name);
    if let Some(p) = &project_root {
        // Project entries inserted second deliberately overwrite the
        // global scope chip for the same name.
        push_yaml_names(&p.join(".rupu/workflows"), "project", &mut by_name);
    }
    let cfg = paths::load_config_for_display(&global, project_root.as_deref(), &pwd, true);
    let prefs = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, false, None, None, None)
        .with_table_flags(absolute, all_columns);

    // Read the run store ONCE and fold it into a latest-run-per-workflow
    // map; reading it per row would be O(workflows x runs), and
    // `RunStore::list` deserializes every `run.json`. A read failure
    // (e.g. the runs dir doesn't exist yet) degrades to "no runs known"
    // rather than blanking the whole listing — this command did no I/O
    // at all before this task and must not gain a new hard-failure mode.
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let latest_runs: Vec<LatestRun> = store
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|r| LatestRun {
            workflow_name: r.workflow_name,
            status: r.status.as_str().to_string(),
            started_at: r.started_at,
            run_id: r.id,
        })
        .collect();
    let latest_by_name = latest_run_by_workflow(&latest_runs);

    // STEPS/SCHEDULE need a real parse of each workflow file — new I/O
    // on a command that previously only read filenames. A workflow that
    // fails to parse still renders as a row (Missing in both columns);
    // one malformed file must never blank the listing.
    let display_rows: Vec<WorkflowListDisplayRow> = by_name
        .iter()
        .map(|(name, scope)| {
            let (steps, schedule) = locate_workflow_in(&global, project_root.as_deref(), name)
                .ok()
                .and_then(|path| std::fs::read_to_string(&path).ok())
                .and_then(|body| rupu_orchestrator::Workflow::parse(&body).ok())
                .map(|wf| (Some(wf.steps.len()), wf.trigger.cron.clone()))
                .unwrap_or((None, None));
            let last_run = latest_by_name
                .get(name.as_str())
                .map(|r| (r.status.clone(), r.started_at));
            WorkflowListDisplayRow {
                name: name.clone(),
                scope: scope.clone(),
                steps,
                schedule,
                last_run,
            }
        })
        .collect();

    let output = WorkflowListOutput {
        prefs,
        report: WorkflowListReport {
            kind: "workflow_list",
            version: 1,
            rows: by_name
                .into_iter()
                .map(|(name, scope)| WorkflowListRow { name, scope })
                .collect(),
        },
        display_rows,
    };
    report::emit_collection(global_format, &output)
}

fn push_yaml_names(dir: &Path, scope: &str, into: &mut BTreeMap<String, String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("yaml") {
            continue;
        }
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            into.insert(stem.to_string(), scope.to_string());
        }
    }
}

async fn show(
    name: &str,
    view: Option<LiveViewMode>,
    no_color: bool,
    theme: Option<&str>,
    pager_flag: Option<bool>,
    global_format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let path = locate_workflow(name)?;
    let body = std::fs::read_to_string(&path)?;

    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    // UI prefs only — lock does not apply (I-7)
    let cfg = paths::load_config_for_display(&global, project_root.as_deref(), &pwd, false);

    let prefs = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, no_color, theme, pager_flag, view);
    let view_mode = prefs.live_view;
    let output = WorkflowShowOutput {
        prefs,
        view_mode,
        report: WorkflowShowReport {
            kind: "workflow_show",
            version: 1,
            item: WorkflowShowItem {
                name: name.to_string(),
                path: path.display().to_string(),
                body,
            },
        },
    };
    report::emit_detail(global_format, &output)
}

fn render_workflow_show_snapshot(
    item: &WorkflowShowItem,
    view_mode: LiveViewMode,
    prefs: &crate::cmd::ui::UiPrefs,
    width: usize,
) -> String {
    let mut rows = vec![
        render_workflow_show_header_line(item, view_mode, width),
        String::new(),
    ];

    match Workflow::parse(&item.body) {
        Ok(workflow) => {
            rows.extend(render_workflow_show_summary_rows(&workflow, item, width));
            rows.push(String::new());
            rows.push(render_workflow_show_section_header(
                "graph",
                "workflow structure",
                width,
            ));
            rows.extend(render_workflow_show_graph(&workflow, width));

            if matches!(view_mode, LiveViewMode::Compact | LiveViewMode::Full) {
                let input_rows = render_workflow_show_inputs(&workflow, width);
                if !input_rows.is_empty() {
                    rows.push(String::new());
                    rows.extend(input_rows);
                }
                let output_rows = render_workflow_show_outputs(&workflow, width);
                if !output_rows.is_empty() {
                    rows.push(String::new());
                    rows.extend(output_rows);
                }
                let detail_rows = render_workflow_show_step_details(&workflow, width);
                if !detail_rows.is_empty() {
                    rows.push(String::new());
                    rows.extend(detail_rows);
                }
            }

            if view_mode == LiveViewMode::Full {
                rows.push(String::new());
                rows.push(render_workflow_show_section_header(
                    "yaml",
                    "raw definition",
                    width,
                ));
                rows.extend(
                    crate::cmd::ui::highlight_yaml(&item.body, prefs)
                        .lines()
                        .map(|line| line.to_string()),
                );
            }
        }
        Err(err) => {
            rows.push(render_workflow_show_kv_row(
                "path",
                &item.path,
                width,
                UiStatus::Active,
            ));
            rows.push(render_workflow_show_kv_row(
                "parse",
                &err.to_string(),
                width,
                UiStatus::Failed,
            ));
            rows.push(String::new());
            rows.push(render_workflow_show_section_header(
                "yaml",
                "raw definition",
                width,
            ));
            rows.extend(
                crate::cmd::ui::highlight_yaml(&item.body, prefs)
                    .lines()
                    .map(|line| line.to_string()),
            );
        }
    }

    rows.join("\n") + "\n"
}

fn render_workflow_show_header_line(
    item: &WorkflowShowItem,
    view_mode: LiveViewMode,
    width: usize,
) -> String {
    let mut buf = String::new();
    let _ = palette::write_colored(&mut buf, "▶", BRAND);
    buf.push(' ');
    let _ = palette::write_bold_colored(&mut buf, "workflow show", BRAND);
    let _ = palette::write_colored(&mut buf, "  ", DIM);
    let _ = palette::write_bold_colored(
        &mut buf,
        &crate::cmd::transcript::truncate_single_line(&item.name, 28),
        BRAND,
    );
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, view_mode.as_str(), DIM);
    truncate_workflow_show_ansi_line(&buf, width)
}

fn render_workflow_show_summary_rows(
    workflow: &Workflow,
    item: &WorkflowShowItem,
    width: usize,
) -> Vec<String> {
    let mut rows = vec![
        render_workflow_show_kv_row("path", &item.path, width, UiStatus::Active),
        render_workflow_show_kv_row(
            "trigger",
            &workflow_trigger_summary(&workflow.trigger),
            width,
            UiStatus::Active,
        ),
        render_workflow_show_kv_row(
            "steps",
            &format!(
                "{}  ·  agents {}  ·  inputs {}  ·  outputs {}",
                workflow.steps.len(),
                collect_workflow_agents(workflow).len(),
                workflow.inputs.len(),
                workflow.contracts.outputs.len()
            ),
            width,
            UiStatus::Active,
        ),
    ];

    if let Some(description) = workflow
        .description
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        rows.push(render_workflow_show_kv_row(
            "description",
            description.trim(),
            width,
            UiStatus::Active,
        ));
    }

    rows.push(render_workflow_show_kv_row(
        "agents",
        &collect_workflow_agents(workflow)
            .into_iter()
            .collect::<Vec<_>>()
            .join(", "),
        width,
        UiStatus::Active,
    ));

    if let Some(autoflow) = workflow.autoflow.as_ref().filter(|value| value.enabled) {
        rows.push(render_workflow_show_kv_row(
            "autoflow",
            &workflow_autoflow_summary(autoflow),
            width,
            UiStatus::Active,
        ));
    }

    if workflow.notify_issue {
        rows.push(render_workflow_show_kv_row(
            "notify",
            "issue comments enabled",
            width,
            UiStatus::Awaiting,
        ));
    }

    rows
}

fn render_workflow_show_inputs(workflow: &Workflow, width: usize) -> Vec<String> {
    if workflow.inputs.is_empty() {
        return Vec::new();
    }

    let mut rows = vec![render_workflow_show_section_header(
        "inputs",
        "declared inputs",
        width,
    )];
    let mut table = crate::output::tables::new_table();
    table.set_header(vec![
        "NAME",
        "TYPE",
        "REQUIRED",
        "DEFAULT",
        "ENUM",
        "DESCRIPTION",
    ]);
    for (name, input) in &workflow.inputs {
        table.add_row(vec![
            comfy_table::Cell::new(name),
            comfy_table::Cell::new(workflow_input_type_name(input.ty)),
            comfy_table::Cell::new(if input.required { "yes" } else { "no" }),
            comfy_table::Cell::new(
                input
                    .default
                    .as_ref()
                    .map(yaml_scalar_inline)
                    .unwrap_or_else(|| "—".into()),
            ),
            comfy_table::Cell::new(if input.allowed.is_empty() {
                "—".to_string()
            } else {
                crate::cmd::transcript::truncate_single_line(&input.allowed.join(", "), 40)
            }),
            comfy_table::Cell::new(
                input
                    .description
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| crate::cmd::transcript::truncate_single_line(value.trim(), 48))
                    .unwrap_or_else(|| "—".into()),
            ),
        ]);
    }
    rows.extend(
        table
            .to_string()
            .lines()
            .map(|line| truncate_workflow_show_ansi_line(line, width)),
    );
    rows
}

fn render_workflow_show_outputs(workflow: &Workflow, width: usize) -> Vec<String> {
    if workflow.contracts.outputs.is_empty() {
        return Vec::new();
    }

    let mut rows = vec![render_workflow_show_section_header(
        "outputs",
        "declared outputs",
        width,
    )];
    let mut table = crate::output::tables::new_table();
    table.set_header(vec!["NAME", "FROM STEP", "FORMAT", "SCHEMA"]);
    for (name, output) in &workflow.contracts.outputs {
        table.add_row(vec![
            comfy_table::Cell::new(name),
            comfy_table::Cell::new(&output.from_step),
            comfy_table::Cell::new(workflow_contract_format_name(output.format)),
            comfy_table::Cell::new(&output.schema),
        ]);
    }
    rows.extend(
        table
            .to_string()
            .lines()
            .map(|line| truncate_workflow_show_ansi_line(line, width)),
    );
    rows
}

fn render_workflow_show_step_details(workflow: &Workflow, width: usize) -> Vec<String> {
    let mut rows = vec![render_workflow_show_section_header(
        "steps",
        "declared steps",
        width,
    )];
    let mut table = crate::output::tables::new_table();
    table.set_header(vec!["ID", "KIND", "PRIMARY", "DETAIL"]);
    for step in &workflow.steps {
        let (kind, primary, detail) = workflow_step_table_summary(step);
        table.add_row(vec![
            comfy_table::Cell::new(&step.id),
            comfy_table::Cell::new(kind),
            comfy_table::Cell::new(primary),
            comfy_table::Cell::new(detail),
        ]);

        if let Some(sub_steps) = &step.parallel {
            for sub in sub_steps {
                table.add_row(vec![
                    comfy_table::Cell::new(format!("  ├─ {}", sub.id)),
                    comfy_table::Cell::new("substep"),
                    comfy_table::Cell::new(&sub.agent),
                    comfy_table::Cell::new(crate::cmd::transcript::truncate_single_line(
                        &sub.prompt,
                        48,
                    )),
                ]);
            }
        }
    }
    rows.extend(
        table
            .to_string()
            .lines()
            .map(|line| truncate_workflow_show_ansi_line(line, width)),
    );
    rows
}

fn render_workflow_show_graph(workflow: &Workflow, width: usize) -> Vec<String> {
    render_graph_rows(workflow, |_| NodeStatus::Waiting)
        .into_iter()
        .map(|row| render_workflow_show_graph_row(&row, width))
        .collect()
}

fn render_workflow_show_graph_row(row: &rupu_app_canvas::GraphRow, width: usize) -> String {
    let mut buf = String::new();
    for cell in &row.cells {
        match cell {
            GraphCell::Pipe(status) => {
                let _ = palette::write_colored(&mut buf, "│", node_status_color(*status));
            }
            GraphCell::Branch(glyph, status) => {
                let _ =
                    palette::write_colored(&mut buf, glyph.as_str(), node_status_color(*status));
            }
            GraphCell::Bullet(status) => {
                let _ = palette::write_bold_colored(
                    &mut buf,
                    &status.glyph().to_string(),
                    node_status_color(*status),
                );
            }
            GraphCell::Space(count) => {
                buf.push_str(&" ".repeat((*count).into()));
            }
            GraphCell::Label(label) => {
                let _ = palette::write_bold_colored(&mut buf, label, BRAND);
            }
            GraphCell::Meta(meta) => {
                let _ = palette::write_colored(&mut buf, meta, DIM);
            }
        }
    }
    truncate_workflow_show_ansi_line(&buf, width)
}

fn render_workflow_show_section_header(label: &str, detail: &str, width: usize) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, BRAND);
    if !detail.is_empty() {
        let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
        let _ = palette::write_colored(&mut buf, detail, DIM);
    }
    truncate_workflow_show_ansi_line(&buf, width)
}

fn render_workflow_show_kv_row(label: &str, value: &str, width: usize, status: UiStatus) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, &format!("{label:<10}"), status.color());
    let _ = palette::write_colored(
        &mut buf,
        &crate::cmd::transcript::truncate_single_line(value, width.saturating_sub(11)),
        DIM,
    );
    truncate_workflow_show_ansi_line(&buf, width)
}

fn workflow_trigger_summary(trigger: &rupu_orchestrator::Trigger) -> String {
    match trigger.on {
        rupu_orchestrator::TriggerKind::Manual => "manual".into(),
        rupu_orchestrator::TriggerKind::Cron => match trigger.cron.as_deref() {
            Some(cron) => format!("cron  ·  {cron}"),
            None => "cron".into(),
        },
        rupu_orchestrator::TriggerKind::Event => {
            let mut parts = vec!["event".to_string()];
            if let Some(event) = trigger.event.as_deref() {
                parts.push(event.to_string());
            }
            if let Some(filter) = trigger
                .filter
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                parts.push(format!(
                    "filter {}",
                    crate::cmd::transcript::truncate_single_line(filter, 40)
                ));
            }
            parts.join("  ·  ")
        }
    }
}

fn workflow_autoflow_summary(autoflow: &rupu_orchestrator::Autoflow) -> String {
    let mut parts = vec![
        format!("{:?}", autoflow.entity).to_ascii_lowercase(),
        format!("priority {}", autoflow.priority),
    ];
    if let Some(source) = autoflow.source.as_deref() {
        parts.push(source.to_string());
    }
    if let Some(ttl) = autoflow
        .claim
        .as_ref()
        .and_then(|claim| claim.ttl.as_deref())
    {
        parts.push(format!("ttl {ttl}"));
    }
    parts.join("  ·  ")
}

fn collect_workflow_agents(workflow: &Workflow) -> std::collections::BTreeSet<String> {
    let mut agents = std::collections::BTreeSet::new();
    for step in &workflow.steps {
        if let Some(agent) = step.agent.as_deref().filter(|value| !value.is_empty()) {
            agents.insert(agent.to_string());
        }
        if let Some(subs) = &step.parallel {
            for sub in subs {
                if !sub.agent.is_empty() {
                    agents.insert(sub.agent.clone());
                }
            }
        }
        if let Some(panel) = &step.panel {
            for panelist in &panel.panelists {
                if !panelist.is_empty() {
                    agents.insert(panelist.clone());
                }
            }
            if let Some(gate) = &panel.gate {
                if !gate.fix_with.is_empty() {
                    agents.insert(gate.fix_with.clone());
                }
            }
        }
    }
    agents
}

fn workflow_step_table_summary(step: &rupu_orchestrator::Step) -> (&'static str, String, String) {
    if let Some(sub_steps) = &step.parallel {
        let primary = format!("{} sub-steps", sub_steps.len());
        let mut detail = String::new();
        if let Some(max_parallel) = step.max_parallel {
            detail.push_str(&format!("max_parallel {max_parallel}"));
        }
        return (
            "parallel",
            primary,
            if detail.is_empty() {
                "—".into()
            } else {
                detail
            },
        );
    }
    if let Some(panel) = &step.panel {
        let primary = format!("{} panelists", panel.panelists.len());
        let mut parts = vec![crate::cmd::transcript::truncate_single_line(
            &panel.panelists.join(", "),
            40,
        )];
        if let Some(max_parallel) = panel.max_parallel {
            parts.push(format!("max_parallel {max_parallel}"));
        }
        if let Some(gate) = &panel.gate {
            parts.push(format!(
                "gate {} → {} ({} iters)",
                gate.until_no_findings_at_severity_or_above.as_str(),
                gate.fix_with,
                gate.max_iterations
            ));
        }
        return ("panel", primary, parts.join("  ·  "));
    }
    if let Some(for_each) = step.for_each.as_deref() {
        let primary = step.agent.clone().unwrap_or_default();
        let mut parts = vec![crate::cmd::transcript::truncate_single_line(for_each, 32)];
        if let Some(max_parallel) = step.max_parallel {
            parts.push(format!("max_parallel {max_parallel}"));
        }
        if step
            .approval
            .as_ref()
            .is_some_and(|approval| approval.required)
        {
            parts.push("approval".into());
        }
        return ("for_each", primary, parts.join("  ·  "));
    }

    // ISSUES.md I-41: gate and action nodes are first-class step kinds and must
    // not fall through to the `linear` arm below, which would print KIND=linear
    // with a BLANK primary column — gates have no `agent:`, and an action step's
    // whole identity is the tool it calls. The graph renderer
    // (`rupu-app-canvas`'s `git_graph.rs`) already renders both correctly; this
    // table was the only view that didn't.
    if rupu_orchestrator::is_approval_gate(step) {
        let mut parts = Vec::new();
        if let Some(approval) = &step.approval {
            if let Some(expr) = approval
                .auto_approve
                .as_deref()
                .filter(|v| !v.trim().is_empty())
            {
                parts.push(format!(
                    "auto_approve {}",
                    crate::cmd::transcript::truncate_single_line(expr, 20)
                ));
            }
            if let Some(secs) = approval.timeout_seconds {
                parts.push(format!("timeout {secs}s"));
            }
            if let Some(on_timeout) = approval.on_timeout {
                parts.push(format!(
                    "on_timeout {}",
                    match on_timeout {
                        rupu_orchestrator::TimeoutAction::Approve => "approve",
                        rupu_orchestrator::TimeoutAction::Reject => "reject",
                        rupu_orchestrator::TimeoutAction::Fail => "fail",
                    }
                ));
            }
            if !approval.on_reject.is_empty() {
                parts.push(format!("on_reject {} step(s)", approval.on_reject.len()));
            }
            if !approval.notify.is_empty() {
                parts.push(format!("notify {}", approval.notify.len()));
            }
        }
        let primary = step
            .approval
            .as_ref()
            .and_then(|a| a.prompt.as_deref())
            .map(|p| crate::cmd::transcript::truncate_single_line(p, 32))
            .unwrap_or_else(|| "—".into());
        return (
            "gate",
            primary,
            if parts.is_empty() {
                "—".into()
            } else {
                parts.join("  ·  ")
            },
        );
    }

    if let Some(action) = &step.action {
        let mut parts = Vec::new();
        if let Some(with) = &step.with {
            if let Some(map) = with.as_object() {
                let mut keys: Vec<String> = map.keys().cloned().collect();
                keys.sort();
                if !keys.is_empty() {
                    parts.push(format!("with {}", keys.join(", ")));
                }
            }
        }
        if let Some(when) = step
            .when
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            parts.push(format!(
                "when {}",
                crate::cmd::transcript::truncate_single_line(when, 28)
            ));
        }
        return (
            "action",
            action.clone(),
            if parts.is_empty() {
                "—".into()
            } else {
                parts.join("  ·  ")
            },
        );
    }

    let primary = step.agent.clone().unwrap_or_default();
    let mut parts = Vec::new();
    if !step.actions.is_empty() {
        parts.push(format!("actions {}", step.actions.join(", ")));
    }
    if let Some(when) = step
        .when
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        parts.push(format!(
            "when {}",
            crate::cmd::transcript::truncate_single_line(when, 28)
        ));
    }
    if step
        .approval
        .as_ref()
        .is_some_and(|approval| approval.required)
    {
        parts.push("approval".into());
    }
    if let Some(contract) = &step.contract {
        parts.push(format!(
            "emits {} ({})",
            contract.emits,
            workflow_contract_format_name(contract.format)
        ));
    }
    (
        "linear",
        primary,
        if parts.is_empty() {
            "—".into()
        } else {
            parts.join("  ·  ")
        },
    )
}

fn yaml_scalar_inline(value: &serde_yaml::Value) -> String {
    serde_yaml::to_string(value)
        .unwrap_or_else(|_| format!("{value:?}"))
        .replace('\n', " ")
        .trim()
        .trim_matches('\'')
        .trim_matches('"')
        .to_string()
}

fn workflow_contract_format_name(format: rupu_orchestrator::ContractFormat) -> &'static str {
    match format {
        rupu_orchestrator::ContractFormat::Json => "json",
        rupu_orchestrator::ContractFormat::Yaml => "yaml",
    }
}

fn workflow_input_type_name(ty: rupu_orchestrator::InputType) -> &'static str {
    match ty {
        rupu_orchestrator::InputType::String => "string",
        rupu_orchestrator::InputType::Int => "int",
        rupu_orchestrator::InputType::Bool => "bool",
    }
}

fn node_status_color(status: NodeStatus) -> owo_colors::Rgb {
    match status {
        NodeStatus::Waiting => DIM,
        NodeStatus::Active | NodeStatus::Working => crate::output::palette::RUNNING,
        NodeStatus::Complete => crate::output::palette::COMPLETE,
        NodeStatus::Failed => crate::output::palette::FAILED,
        NodeStatus::SoftFailed => crate::output::palette::SOFT_FAILED,
        NodeStatus::Awaiting => crate::output::palette::AWAITING,
        NodeStatus::Retrying => crate::output::palette::RETRYING,
        NodeStatus::Skipped => crate::output::palette::SKIPPED,
    }
}

fn truncate_workflow_show_ansi_line(value: &str, width: usize) -> String {
    if visible_len(value) <= width {
        value.to_string()
    } else {
        wrap_with_ansi(value, width)
            .into_iter()
            .next()
            .unwrap_or_default()
    }
}

/// Minimal valid workflow that parses through the orchestrator: one
/// linear step delegating to an agent. Comments mark common extension
/// points without locking the user into them.
const WORKFLOW_TEMPLATE: &str = r#"name: {{name}}
description: # one-line summary of what this workflow does

# Optional inputs become `{{ inputs.<key> }}` in step prompts.
# inputs:
#   topic:
#     type: string
#     required: true
#     description: What the workflow operates on.

steps:
  - id: main
    agent: # agent name from `rupu agent list`
    actions: []
    prompt: |
      Replace this with the prompt the agent should receive. You can
      reference inputs as {{ inputs.topic }} and prior step outputs as
      {{ steps.<id>.output }}.
"#;

/// A workflow generation request naming the agents and skills installed in
/// the global layer and, when given, the project's `.rupu`, so generated
/// steps reference ones that exist. Shared with the CP's generator.
pub(crate) fn workflow_gen_request(
    global: &Path,
    project_rupu: Option<&Path>,
    description: String,
    provider: String,
    model: String,
) -> rupu_orchestrator::GenerateRequest {
    rupu_orchestrator::GenerateRequest {
        kind: rupu_orchestrator::GenKind::Workflow,
        description,
        provider,
        model,
        available_agents: load_agent_specs(global, project_rupu)
            .map(|specs| specs.into_iter().map(|s| s.name).collect())
            .unwrap_or_default(),
        available_skills: rupu_orchestrator::generate::installed_skill_names(global, project_rupu),
    }
}

async fn create(
    name: Option<String>,
    scope: Option<String>,
    editor_override: Option<&str>,
    describe: Option<String>,
    gen_provider: Option<String>,
    gen_model: Option<String>,
    host: &str,
) -> anyhow::Result<()> {
    if host != "local" {
        anyhow::bail!("host `{host}` is not available (only `local` today)");
    }
    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;

    let scope = match scope {
        Some(s) => s,
        None => crate::cmd::create_common::prompt_scope("workflow", project_root.as_deref())?,
    };
    let name = match name {
        Some(n) => {
            crate::cmd::create_common::validate_name(n.trim())?;
            n.trim().to_string()
        }
        None => crate::cmd::create_common::prompt_name("workflow")?,
    };

    let dir = crate::cmd::create_common::target_dir(
        &scope,
        &global,
        project_root.as_deref(),
        "workflows",
    )?;
    let target = dir.join(format!("{name}.yaml"));
    let yml_sibling = dir.join(format!("{name}.yml"));
    if target.exists() || yml_sibling.exists() {
        let existing = if target.exists() {
            &target
        } else {
            &yml_sibling
        };
        anyhow::bail!(
            "workflow `{name}` already exists at {} — use `rupu workflow edit {name}` to modify",
            existing.display()
        );
    }
    std::fs::create_dir_all(&dir)?;

    let contents = match describe {
        Some(desc) => {
            // Loaded here (rather than at its previous spot, right before
            // `gen_provider_config` below) so the SAME config also builds
            // the resolver: a declared account's SSO credential must be
            // reachable when generating a workflow via `--gen-provider`.
            let gen_cfg = layered_config_workflow(&global, project_root.as_deref(), &pwd)?;
            let resolver = crate::accounts::resolver_for(&gen_cfg);
            let (provider, model) = match (gen_provider, gen_model) {
                (Some(p), Some(m)) => (p, m),
                (Some(p), None) => {
                    let m = rupu_orchestrator::generate::DEFAULT_GEN_MODELS
                        .iter()
                        .find(|(n, _)| *n == p.as_str())
                        .map(|(_, m)| m.to_string())
                        .ok_or_else(|| anyhow::anyhow!("unknown --gen-provider `{p}`"))?;
                    (p, m)
                }
                (None, Some(m)) => {
                    anyhow::bail!("--gen-model `{m}` requires --gen-provider to be set")
                }
                (None, None) => rupu_orchestrator::pick_default_gen_model(&resolver)
                    .await
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "no authenticated provider; run `rupu auth login` or pass \
                             --gen-provider/--gen-model"
                        )
                    })?,
            };
            println!("generating workflow `{name}` via {provider}/{model}\u{2026}");
            let project_rupu = project_root.as_ref().map(|p| p.join(".rupu"));
            let req = workflow_gen_request(&global, project_rupu.as_deref(), desc, provider, model);
            // ISSUES.md I-74: pass the operator's `[providers.<name>]`
            // settings through instead of silently generating with none.
            // (`gen_cfg` was loaded above, alongside the resolver.)
            let gen_provider_config = rupu_runtime::provider_factory::ProviderConfig::for_agent(
                &req.provider,
                &gen_cfg.providers,
                Default::default(),
                Some(gen_cfg.recovery.server_side_fallback),
            );
            let outcome =
                rupu_orchestrator::generate_definition(&req, &resolver, &gen_provider_config)
                    .await?;
            outcome.content
        }
        None => WORKFLOW_TEMPLATE.replace("{{name}}", &name),
    };

    std::fs::write(&target, &contents)?;
    println!("created {} ({scope})", target.display());

    crate::cmd::editor::open_for_edit(editor_override, &target)?;

    match Workflow::parse_file(&target) {
        Ok(_) => {
            println!("\u{2713} {name}: workflow YAML parses cleanly");
            Ok(())
        }
        Err(e) => {
            eprintln!("\u{26a0} {name}: failed to re-parse after save:\n  {e}");
            Ok(())
        }
    }
}

async fn edit(
    name: &str,
    scope: Option<&str>,
    editor_override: Option<&str>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;

    let target = resolve_workflow_path(name, scope, &global, project_root.as_deref())?;
    let scope_label = if target.starts_with(&global) {
        "global"
    } else {
        "project"
    };
    println!("editing {} ({scope_label})", target.display());

    crate::cmd::editor::open_for_edit(editor_override, &target)?;

    match Workflow::parse_file(&target) {
        Ok(_) => {
            println!("✓ {name}: workflow YAML parses cleanly");
            Ok(())
        }
        Err(e) => {
            eprintln!("⚠ {name}: failed to re-parse after save:\n  {e}");
            Ok(())
        }
    }
}

/// Pick the on-disk file to edit. With `--scope` set we honor it
/// strictly; without it we prefer the project shadow if present and
/// fall back to global. Tries `.yaml` first, then `.yml`.
fn resolve_workflow_path(
    name: &str,
    scope: Option<&str>,
    global: &Path,
    project_root: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let candidates_for = |dir: PathBuf| -> Vec<PathBuf> {
        vec![
            dir.join(format!("{name}.yaml")),
            dir.join(format!("{name}.yml")),
        ]
    };

    let project_dir = project_root.map(|p| p.join(".rupu").join("workflows"));
    let global_dir = global.join("workflows");

    let pick =
        |dir: PathBuf| -> Option<PathBuf> { candidates_for(dir).into_iter().find(|p| p.exists()) };

    match scope {
        Some("project") => match project_dir {
            Some(d) => pick(d.clone()).ok_or_else(|| {
                anyhow::anyhow!(
                    "workflow `{name}` not found at project scope ({}/{name}.{{yaml,yml}})",
                    d.display()
                )
            }),
            None => Err(anyhow::anyhow!(
                "no project root detected; cannot use --scope project"
            )),
        },
        Some("global") => pick(global_dir.clone()).ok_or_else(|| {
            anyhow::anyhow!(
                "workflow `{name}` not found at global scope ({}/{name}.{{yaml,yml}})",
                global_dir.display()
            )
        }),
        Some(other) => Err(anyhow::anyhow!(
            "invalid --scope `{other}` (expected `global` or `project`)"
        )),
        None => {
            if let Some(d) = project_dir {
                if let Some(p) = pick(d) {
                    return Ok(p);
                }
            }
            pick(global_dir).ok_or_else(|| {
                anyhow::anyhow!("workflow `{name}` not found in project or global workflows dir")
            })
        }
    }
}

/// Read + parse a run's persisted workflow snapshot — no config/resolver/
/// MCP-registry/dispatcher rebuild, just the YAML on disk. Shared by
/// [`gate_on_timeout_for`] and [`gate_on_timeout_for_step`] so callers on
/// the same run don't each pay for their own read + parse.
fn read_and_parse_workflow_snapshot(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
) -> anyhow::Result<rupu_orchestrator::Workflow> {
    let body = store
        .read_workflow_snapshot(run_id)
        .map_err(|e| anyhow::anyhow!("read workflow snapshot: {e}"))?;
    rupu_orchestrator::Workflow::parse(&body)
        .map_err(|e| anyhow::anyhow!("parse workflow snapshot: {e}"))
}

/// Resolve `record`'s gate `on_timeout` policy for the lazy-expiry
/// checks the CLI does before an `approve` / the `runs` listing's
/// sweep, by loading the run's persisted workflow snapshot.
/// Best-effort — any failure (unreadable/unparseable snapshot, no
/// awaiting step, step isn't a gate NODE, no `on_timeout` set)
/// collapses to `None`, which `expire_if_overdue` treats as the
/// default `Fail`.
///
/// **Sole-gate-shaped** — resolves the policy for `record.awaiting_step_id`
/// (the compat mirror of the FIRST parked gate). Task 5b-2a's per-gate
/// callers (an explicit `--gate <id>`) want
/// [`gate_on_timeout_for_step`] instead.
fn gate_on_timeout_for(
    store: &rupu_orchestrator::RunStore,
    record: &rupu_orchestrator::RunRecord,
) -> Option<rupu_orchestrator::TimeoutAction> {
    let step_id = record.awaiting_step_id.as_deref()?;
    gate_on_timeout_for_step(store, record, step_id)
}

/// Per-gate counterpart to [`gate_on_timeout_for`] (Task 5b-2a): resolve
/// the `on_timeout` routing for the gate NODE named `step_id`, independent
/// of which gate the compat fields happen to mirror. Used by `approve`/
/// `reject`'s `--gate`-targeted overdue pre-check.
fn gate_on_timeout_for_step(
    store: &rupu_orchestrator::RunStore,
    record: &rupu_orchestrator::RunRecord,
    step_id: &str,
) -> Option<rupu_orchestrator::TimeoutAction> {
    let workflow = match read_and_parse_workflow_snapshot(store, &record.id) {
        Ok(wf) => wf,
        Err(e) => {
            eprintln!(
                "warning: could not read workflow snapshot for run {} to resolve gate \
                 on_timeout; defaulting to `fail`: {e}",
                record.id
            );
            return None;
        }
    };
    rupu_orchestrator::gate_timeout_action(&workflow, step_id)
}

// `cheap_on_reject_chain_len` (a pre-check that skipped
// `build_reject_cleanup_opts` + `run_reject_cleanup` entirely for an empty
// `on_reject:` chain) was removed as part of I-36: `run_reject_cleanup` is
// the ONLY caller of `emit_gate_result`, so skipping it for an empty chain
// meant no gate decision row was ever written for that reject. Every
// caller now runs the (heavier, but still correct) full rebuild
// unconditionally; `build_reject_cleanup_opts` still returns the chain
// length so callers can decide whether to print "cleanup: N step(s)
// executed".

async fn runs(
    limit: usize,
    status_filter: Option<&str>,
    issue_filter: Option<&str>,
    no_color: bool,
    global_format: Option<OutputFormat>,
    absolute: bool,
    all_columns: bool,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let runs_dir = global.join("runs");
    let store = rupu_orchestrator::RunStore::new(runs_dir.clone());
    let mut all = store
        .list()
        .map_err(|e| anyhow::anyhow!("run-store list failed: {e}"))?;

    // Lazy expiry: any AwaitingApproval row whose expires_at is in
    // the past gets resolved per the gate's `on_timeout` policy
    // (default `fail`) before we render. Operators learn about
    // expired runs the next time they look at the list.
    let now = chrono::Utc::now();
    for r in &mut all {
        // Native session command inspection is read-only even when an overdue
        // gate would normally be lazily expired by this CLI listing.
        if std::env::var_os("RUPU_SESSION_READ_ONLY").is_some() {
            break;
        }

        let on_timeout = gate_on_timeout_for(&store, r);

        // ISSUES.md I-25: `rupu workflow runs` is a *listing* command and
        // must have no external side effects — merely running it must
        // never post comments, open PRs, or run agent steps against
        // external systems. `expire_if_overdue` itself is safe to call
        // lazily here for `on_timeout: approve` (it deliberately leaves the
        // record `AwaitingApproval`; nothing but an informational
        // `println!` follows) and for `fail`/unset (the record is fully
        // finalized inside the expire call itself — there is no cleanup
        // chain to run). `reject` is the one case that is NOT safe: this
        // listing must never itself execute the gate's `on_reject` chain,
        // and it also must not even flip the record to `Rejected`, because
        // that finalization and the chain execution are supposed to
        // happen together and only the `cp serve` gate sweep is allowed to
        // do both. `sweep_decision` (`crates/rupu-cli/src/cmd/cp.rs`) only
        // ever produces `ExpireThenCleanupReject` for a run still
        // `AwaitingApproval`; every other status falls through to `Skip`.
        // So if this listing expired the run to `Rejected` on its own (as
        // it used to, right before running the chain inline), the sweep
        // would classify it `Skip` on every later tick and the
        // `on_reject` chain would never run at all — trading a
        // side-effecting read for a silently dropped cleanup, which is
        // worse. We therefore skip calling `expire_if_overdue` entirely
        // for `on_timeout: reject`: the run stays parked `AwaitingApproval`
        // and resolving it (expiring it AND running its `on_reject` chain,
        // together, in the same tick) becomes solely the `cp serve` gate
        // sweep's job. If the sweep is disabled
        // (`[cp].gate_sweep_enabled = false`) or `rupu cp serve` is never
        // started, such a gate simply stays parked until an operator runs
        // `rupu workflow reject` by hand — there is no other path that
        // will resolve it.
        if on_timeout == Some(rupu_orchestrator::TimeoutAction::Reject) {
            // ISSUES.md I-80: this listing deliberately leaves the gate
            // parked (see the I-25 note above), which means an operator who
            // never runs `rupu cp serve` would otherwise see an overdue gate
            // sit here forever with no explanation. Say so once, with the
            // manual remedy, rather than letting the dependency stay
            // invisible. Only fires for a gate that is ACTUALLY overdue —
            // a reject gate still within its timeout is just parked normally
            // and needs no comment.
            if r.expires_at.is_some_and(|exp| exp <= now) {
                println!(
                    "rupu: run {} has an overdue gate with on_timeout: reject — \
                     resolution is performed by `rupu cp serve`'s gate sweep.\n      \
                     If you don't run `cp serve`, resolve it with \
                     `rupu workflow reject {} --reason \"...\"`.",
                    r.id, r.id
                );
            }
            continue;
        }

        // On the blocking pool: the expiry re-decides under the run lock.
        let expired = {
            let mut rec = r.clone();
            store
                .blocking(move |s| {
                    let outcome = s.expire_if_overdue(&mut rec, now, on_timeout)?;
                    Ok::<_, rupu_orchestrator::RunStoreError>((outcome, rec))
                })
                .await
                .map(|(outcome, rec)| {
                    *r = rec;
                    outcome
                })
        };
        match expired {
            Ok(Some(rupu_orchestrator::TimeoutAction::Approve)) => {
                println!(
                    "rupu: gate timed out with on_timeout: approve — \
                     run `rupu workflow approve {}` to resume",
                    r.id
                );
            }
            // Unreachable: `on_timeout == Some(Reject)` is filtered out
            // above before this call, so `expire_if_overdue` can never
            // return `Reject` here.
            Ok(Some(rupu_orchestrator::TimeoutAction::Reject)) => {}
            Ok(Some(rupu_orchestrator::TimeoutAction::Fail)) | Ok(None) => {}
            Err(e) => {
                eprintln!("warning: expiry check failed for run {}: {e}", r.id);
            }
        }
    }

    // Normalize the optional issue filter once. Accepts the same
    // forms `rupu issues show / run` accept; we resolve to the
    // canonical `<tracker>:<project>/issues/<N>` text and compare
    // against `RunRecord.issue_ref` verbatim.
    let issue_filter_canonical: Option<String> = match issue_filter {
        None => None,
        Some(s) => Some(super::issues::canonical_issue_ref(s)?),
    };

    let filtered: Vec<_> = all
        .into_iter()
        .filter(|r| match status_filter {
            None => true,
            Some(s) => r.status.as_str() == s,
        })
        .filter(|r| match &issue_filter_canonical {
            None => true,
            Some(canonical) => r.issue_ref.as_deref() == Some(canonical.as_str()),
        })
        .take(limit)
        .collect();

    if filtered.is_empty()
        && matches!(
            global_format.unwrap_or(OutputFormat::Table),
            OutputFormat::Table
        )
    {
        let scope = match (status_filter, issue_filter_canonical.as_deref()) {
            (None, None) => "(no runs yet — use `rupu workflow run <name>` to create one)".into(),
            (Some(s), None) => format!("(no runs match status={s})"),
            (None, Some(i)) => format!("(no runs match issue={i})"),
            (Some(s), Some(i)) => format!("(no runs match status={s}, issue={i})"),
        };
        println!("{scope}");
        return Ok(());
    }

    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    let cfg = paths::load_config_for_display(&global, project_root.as_deref(), &pwd, true);
    let prefs = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, no_color, None, None, None)
        .with_table_flags(absolute, all_columns);

    let rows: Vec<WorkflowRunsRow> = filtered
        .iter()
        .map(|run| {
            let agg = aggregate_run_usage_from_store(&store, &run.id);
            WorkflowRunsRow {
                run_id: run.id.clone(),
                codename: crate::output::codename::display_codename(
                    run.codename.as_deref(),
                    &run.id,
                    None,
                ),
                status: run.status.as_str().to_string(),
                started_at: run.started_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                duration_seconds: run
                    .finished_at
                    .map(|finished| (finished - run.started_at).num_seconds()),
                expires_in_seconds: run.expires_at.map(|expires| (expires - now).num_seconds()),
                total_tokens: total_tokens(&agg),
                cost_usd: run_cost_usd(&agg, &cfg.pricing),
                workflow: run.workflow_name.clone(),
            }
        })
        .collect();
    let output = WorkflowRunsOutput {
        prefs,
        report: WorkflowRunsReport {
            kind: "workflow_runs",
            version: 1,
            summary: WorkflowRunsSummary {
                count: rows.len(),
                limit,
                status_filter: status_filter.map(str::to_string),
                issue_filter: issue_filter_canonical,
            },
            rows,
        },
    };
    report::emit_collection(global_format, &output)
}

/// One run's usage rows (by provider, model, agent) from the shared usage
/// fold ([`rupu_orchestrator::usage_summary::run_usage`]): every usage-ledger row — fan-out
/// units, panelists and dispatched sub-agents included, running steps
/// too — plus a fold of any known transcript without ledger rows (legacy
/// runs, remote mirrors). The same definition the control plane serves,
/// so `rupu workflow runs` / `show-run` can't disagree with it; scoped to
/// one run, so nothing is double-counted across runs.
fn aggregate_run_usage_from_store(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
) -> Vec<rupu_transcript::UsageRow> {
    rupu_orchestrator::usage_summary::run_usage(store, run_id)
        .rows
        .clone()
}

fn total_tokens(rows: &[rupu_transcript::UsageRow]) -> u64 {
    rows.iter().map(|r| r.input_tokens + r.output_tokens).sum()
}

fn run_cost_usd(
    rows: &[rupu_transcript::UsageRow],
    pricing: &rupu_config::PricingConfig,
) -> Option<f64> {
    let mut total = 0.0f64;
    let mut any = false;
    for r in rows {
        if let Some(c) = rupu_orchestrator::usage_summary::price_row(pricing, r) {
            total += c.usd;
            any = true;
        }
    }
    any.then_some(total)
}

/// Global + customer + project config, strictly: a dangling customer
/// assignment or a malformed layer is an error. `create --gen-provider`
/// propagates it (the config picks the provider). Display callers use
/// [`paths::load_config_for_display`] instead, which logs and degrades.
fn layered_config_workflow(
    global: &std::path::Path,
    project_root: Option<&std::path::Path>,
    run_dir: &std::path::Path,
) -> anyhow::Result<rupu_config::Config> {
    let cfg_paths = paths::config_paths(global, project_root, run_dir)?;
    Ok(rupu_config::layer_files_locked(cfg_paths.layers())?)
}

/// Minimal per-run metadata needed to disambiguate a run-id fragment
/// match. Deliberately not `RunRecord` itself: building a full record
/// in a unit test means spelling out every field, and that crate's
/// `sample_record` helper is test-private. This holds only what the
/// ambiguity message needs.
struct RunCandidate {
    id: String,
    workflow_name: String,
    /// Crew part of the run's codename (stored or legacy-derived).
    crew: String,
    status: rupu_orchestrator::RunStatus,
    started_at: chrono::DateTime<chrono::Utc>,
}

/// Resolve a run-id fragment against a candidate list.
///
/// Pure, so it is unit-testable without a `RunStore`.
///
/// Accepts a full id, the compact `head…tail` form printed by tables, a
/// bare suffix, or an unambiguous prefix.
fn resolve_run_id(candidates: &[RunCandidate], fragment: &str) -> anyhow::Result<String> {
    use crate::output::ids::{resolve, Resolution};

    let ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
    if ids.iter().any(|i| i == fragment) {
        return Ok(fragment.to_string());
    }
    let crews: Vec<crate::output::codename::CrewCandidate> = candidates
        .iter()
        .map(|c| crate::output::codename::CrewCandidate {
            id: c.id.clone(),
            crew: c.crew.clone(),
            started_at: c.started_at,
        })
        .collect();
    if let Some(id) = crate::output::codename::resolve_codename_fragment(&crews, fragment) {
        return Ok(id);
    }
    match resolve(&ids, fragment) {
        Resolution::Unique(id) => Ok(id),
        Resolution::NotFound => anyhow::bail!("unknown run: {fragment}"),
        Resolution::Ambiguous(matches) => {
            // Every candidate at full length, with disambiguating
            // context (workflow name, status, started-at) — the fast
            // path above (`store.exists`) already returned for the
            // common case, so this branch, which needs the records
            // anyway to detect the ambiguity, is the only place this
            // context is needed. No extra I/O.
            let now = chrono::Utc::now();
            let name_width = matches
                .iter()
                .filter_map(|id| candidates.iter().find(|c| &c.id == id))
                .map(|c| c.workflow_name.chars().count())
                .max()
                .unwrap_or(0);
            let status_width = matches
                .iter()
                .filter_map(|id| candidates.iter().find(|c| &c.id == id))
                .map(|c| c.status.as_str().chars().count())
                .max()
                .unwrap_or(0);
            let mut msg = format!(
                "ambiguous run id — {} runs match `{fragment}`",
                matches.len()
            );
            for id in &matches {
                match candidates.iter().find(|c| &c.id == id) {
                    Some(c) => {
                        let when = crate::output::fmt::relative_time(c.started_at, now);
                        msg.push_str(&format!(
                            "\n  {id}  {:<name_width$}  {:<status_width$}  {when}",
                            c.workflow_name,
                            c.status.as_str(),
                        ));
                    }
                    None => msg.push_str(&format!("\n  {id}")),
                }
            }
            anyhow::bail!(msg)
        }
    }
}

/// Gather active and archived run ids and resolve `fragment` against
/// both, so an archived run is never shadowed by an active one.
///
/// `pub(crate)` so `cmd::run` can route through the SAME resolution
/// `cmd::workflow` uses — one shared implementation means `rupu run show`
/// and `rupu workflow show-run` accept identical identifiers instead of
/// silently diverging.
///
/// Checks `store.exists(fragment)` first: an exact id — the common case of
/// pasting back what a previous command just printed — costs two `is_file`
/// stats via [`RunStore::exists`], not a full deserialize of every run on
/// disk. `exists` covers both the active and archived scopes, so an
/// archived run's exact id still resolves without falling through to the
/// `list()`/`list_archived()` scan below.
pub(crate) fn resolve_run_fragment(
    store: &rupu_orchestrator::RunStore,
    fragment: &str,
) -> anyhow::Result<String> {
    if store.exists(fragment) {
        return Ok(fragment.to_string());
    }
    // NOTE: the field is `id`, not `run_id` (runs.rs:107).
    let mut records = store.list().context("list runs")?;
    records.extend(store.list_archived().context("list archived runs")?);
    let candidates: Vec<RunCandidate> = records
        .into_iter()
        .map(|r| RunCandidate {
            crew: crate::output::codename::display_codename(r.codename.as_deref(), &r.id, None),
            id: r.id,
            workflow_name: r.workflow_name,
            status: r.status,
            started_at: r.started_at,
        })
        .collect();
    resolve_run_id(&candidates, fragment)
}

async fn show_run(
    run_id: &str,
    view: Option<LiveViewMode>,
    no_color: bool,
    pager_flag: Option<bool>,
    global_format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    let cfg = paths::load_config_for_display(&global, project_root.as_deref(), &pwd, true);
    let prefs = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, no_color, None, pager_flag, view);
    let runs_dir = global.join("runs");
    let store = rupu_orchestrator::RunStore::new(runs_dir.clone());
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();
    let record = store.load(run_id).map_err(|e| {
        anyhow::anyhow!(
            "run not found: {e}\n  hint: list runs with `rupu workflow runs` \
                 or start one with `rupu workflow run <name>`"
        )
    })?;
    let rows = store
        .read_step_results(run_id)
        .map_err(|e| anyhow::anyhow!("read step results failed: {e}"))?;

    let warnings = crate::output::run_model::RunView::warnings_from_run_dir(&store, run_id);
    let usage_rows = aggregate_run_usage_from_store(&store, run_id);
    let usage_detail_rows = usage_rows
        .iter()
        .map(|r| WorkflowShowRunUsageRow {
            provider: r.provider.clone(),
            model: r.model.clone(),
            agent: r.agent.clone(),
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            cached_tokens: r.cached_tokens,
            cost_usd: rupu_orchestrator::usage_summary::price_row(&cfg.pricing, r).map(|c| c.usd),
        })
        .collect::<Vec<_>>();
    let usage_totals = (!usage_rows.is_empty()).then(|| WorkflowShowRunUsageTotals {
        input_tokens: usage_rows.iter().map(|r| r.input_tokens).sum(),
        output_tokens: usage_rows.iter().map(|r| r.output_tokens).sum(),
        cached_tokens: usage_rows.iter().map(|r| r.cached_tokens).sum(),
        cost_usd: run_cost_usd(&usage_rows, &cfg.pricing),
    });
    let step_rows = rows
        .iter()
        .map(|row| WorkflowShowRunStep {
            step_id: row.step_id.clone(),
            status: if row.skipped {
                "skipped".into()
            } else if row.success {
                "ok".into()
            } else {
                "fail".into()
            },
            transcript_path: row.transcript_path.display().to_string(),
            items: row
                .items
                .iter()
                .map(|item| WorkflowShowRunStepItem {
                    label: if !item.sub_id.is_empty() {
                        item.sub_id.clone()
                    } else {
                        format!("[{}]", item.index)
                    },
                    status: if item.success {
                        "ok".into()
                    } else {
                        "fail".into()
                    },
                    transcript_path: item.transcript_path.display().to_string(),
                })
                .collect(),
        })
        .collect();
    let view_mode = prefs.live_view;
    let output = WorkflowShowRunOutput {
        prefs,
        view_mode,
        record: record.clone(),
        step_results_log: runs_dir.join(run_id).join("step_results.jsonl"),
        report: WorkflowShowRunReport {
            kind: "workflow_show_run",
            version: 1,
            item: WorkflowShowRunItem {
                run_id: record.id,
                workflow: record.workflow_name,
                status: record.status.as_str().to_string(),
                workspace_id: record.workspace_id,
                workspace_path: record.workspace_path.display().to_string(),
                started_at: record
                    .started_at
                    .format("%Y-%m-%d %H:%M:%S UTC")
                    .to_string(),
                finished_at: record
                    .finished_at
                    .map(|value| value.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
                inputs: record.inputs,
                error: record.error_message,
                awaiting_step: record.awaiting_step_id,
                awaiting_since: record
                    .awaiting_since
                    .map(|value| value.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
                expires_at: record
                    .expires_at
                    .map(|value| value.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
                steps: step_rows,
                warnings,
                usage_rows: usage_detail_rows,
                usage_totals,
            },
        },
    };
    report::emit_event(global_format, &output)
}

/// User-facing message for `ApprovalError::AmbiguousGate` (Task 5b-2a) —
/// pulled out of [`resolve_approve_gate`]/[`resolve_reject_gate`] so it's
/// unit-testable without the full CLI wiring those async fns need
/// (config/resolver/MCP registry). Lists every candidate gate id and
/// tells the operator which flag resolves it.
fn ambiguous_gate_message(action: &str, run_id: &str, candidates: &[String]) -> String {
    format!(
        "run `{run_id}` has {} pending gates ({}) — pass --gate <STEP_ID> to {action} one, \
         e.g. `rupu workflow {action} {run_id} --gate {}`",
        candidates.len(),
        candidates.join(", "),
        candidates
            .first()
            .map(String::as_str)
            .unwrap_or("<STEP_ID>"),
    )
}

/// Outcome of [`resolve_approve_gate`] — phase 1 of `approve` (Task
/// 5b-2a).
#[derive(Debug)]
enum ApproveGateOutcome {
    /// The targeted gate was approved; resume from this step id.
    Approved {
        step_id: String,
        /// I-36: the operator's identity, threaded into
        /// `resume::resume_run` -> `ResumeState::from_approval_with_actor`
        /// so the gate's persisted decision names who approved.
        approver: String,
        /// I-38: `true` when this approve landed on an already-overdue
        /// `on_timeout: approve` gate (this call merely observed/confirmed
        /// a decision the gate's own policy already made) — flips the
        /// persisted decision's `via` from `"human"` to `"timeout"`.
        via_timeout: bool,
    },
    /// The gate had already auto-rejected on `on_timeout: reject` before
    /// this operator approve landed — the store already finalized the run
    /// `Rejected`. The caller (phase 2, async) still needs to run the
    /// on_reject cleanup chain for `step_id`.
    ExpiredRejected {
        step_id: String,
        reason: String,
        /// I-36: who observed/reported the already-expired gate (this
        /// call's operator, even though the actual decision was
        /// timeout-driven — see `run_reject_cleanup`'s `approver` doc).
        approver: String,
    },
}

/// Phase 1 of `approve` (Task 5b-2a): the overdue pre-check message +
/// `store.approve_gate` call + friendly error mapping, split out of
/// `approve` itself so this gate-targeting logic is unit-testable without
/// the full resume wiring (config/resolver/MCP registry/dispatcher) phase
/// 2 needs. `gate: None` is the legacy sole-gate case — identical
/// behavior to before this task; `gate: Some(id)` targets that gate,
/// leaving any other parked gate untouched.
fn resolve_approve_gate(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
    gate: Option<&str>,
    approver_override: Option<&str>,
) -> anyhow::Result<ApproveGateOutcome> {
    // ISSUES.md I-82: a web-initiated approve threads its true actor in via
    // `approver_override` (ultimately `--approver`, set by the cp-serve
    // resume worker from the run's `resume_approver` marker); a direct
    // operator invocation passes `None` and falls back to the OS user, as
    // before this override existed.
    let approver = approver_override
        .map(str::to_string)
        .unwrap_or_else(whoami::username);

    // `store.approve_gate()` treats a timed-out `on_timeout: approve`
    // gate identically to an operator approve (it falls through and
    // resumes normally) — it has no way to tell the caller that's what
    // happened, so detect it here first purely to print a distinct
    // message before making the same library call. Task 5b-2a: check the
    // TARGETED gate's own overdue-ness/policy (falling back to the
    // compat-mirrored first gate when `--gate` is omitted) rather than
    // always the first gate in the set — a multi-gate run's other gates
    // may have different policies entirely.
    //
    // I-38: `via_timeout` captures this same detection (previously used
    // only for the `println!` below and then discarded) so the caller can
    // thread it into the resumed run's gate decision — a sweep-driven
    // `on_timeout: approve` must record `via: "timeout"`, not `"human"`.
    let mut via_timeout = false;
    if let Ok(record) = store.load(run_id) {
        let target_step_id = gate
            .map(str::to_string)
            .or_else(|| record.awaiting_step_id.clone());
        if let Some(step_id) = target_step_id {
            let gate_expires_at = record
                .awaiting_gates()
                .into_iter()
                .find(|g| g.step_id == step_id)
                .and_then(|g| g.expires_at);
            let overdue = record.status == rupu_orchestrator::RunStatus::AwaitingApproval
                && gate_expires_at.is_some_and(|exp| chrono::Utc::now() > exp);
            if overdue
                && gate_on_timeout_for_step(store, &record, &step_id)
                    == Some(rupu_orchestrator::TimeoutAction::Approve)
            {
                via_timeout = true;
                println!(
                    "rupu: gate `{step_id}` timed out with on_timeout: approve — \
                     auto-approving and resuming"
                );
            }
        }
    }

    // Library call replaces inline load + expire-check + status check +
    // mutate + update. Re-entering run_workflow stays in the CLI because
    // the TUI uses a different resume model.
    match store.approve_gate(run_id, &approver, chrono::Utc::now(), gate) {
        Ok(rupu_orchestrator::ApprovalDecision::Approved { step_id, .. }) => {
            Ok(ApproveGateOutcome::Approved {
                step_id,
                approver,
                via_timeout,
            })
        }
        Err(rupu_orchestrator::ApprovalError::Expired(msg)) => {
            anyhow::bail!("approval expired before it was acted on — {msg}");
        }
        Err(rupu_orchestrator::ApprovalError::ExpiredRejected { step_id, reason }) => {
            // The gate's own `on_timeout: reject` policy fired before
            // this operator approve landed — the store already
            // finalized the run as `Rejected`. Report it; the caller
            // runs the same `on_reject` cleanup chain a normal reject
            // does.
            println!(
                "rupu: gate timed out (on_timeout: reject) — run {run_id} auto-rejected at step `{step_id}`"
            );
            Ok(ApproveGateOutcome::ExpiredRejected {
                step_id,
                reason,
                approver,
            })
        }
        Err(rupu_orchestrator::ApprovalError::NotAwaiting(s)) => {
            anyhow::bail!(
                "run is `{s}`, not `awaiting_approval` — only paused runs can be approved",
            );
        }
        Err(rupu_orchestrator::ApprovalError::NoAwaitingStep) => {
            anyhow::bail!("run has no awaiting_step_id; record may be corrupt");
        }
        Err(rupu_orchestrator::ApprovalError::NotFound(id)) => {
            anyhow::bail!(
                "run not found: {id}\n  hint: \
                 list paused runs with `rupu workflow runs --status awaiting_approval`"
            );
        }
        Err(rupu_orchestrator::ApprovalError::AmbiguousGate { run_id, candidates }) => {
            anyhow::bail!(ambiguous_gate_message("approve", &run_id, &candidates));
        }
        Err(rupu_orchestrator::ApprovalError::GateNotFound { run_id, step_id }) => {
            anyhow::bail!(
                "gate `{step_id}` is not awaiting approval on run `{run_id}` — check \
                 `rupu workflow show-run {run_id}` for the currently parked gate ids"
            );
        }
        Err(rupu_orchestrator::ApprovalError::GateAlreadyDecided {
            run_id,
            step_id,
            verdict,
        }) => {
            anyhow::bail!(
                "gate `{step_id}` on run `{run_id}` was already {} — that decision stands \
                 (`rupu workflow resume {run_id}` applies it if nothing is running the run)",
                verdict.as_str()
            );
        }
        Err(e) => Err(anyhow::anyhow!("approve: {e}")),
        Ok(other) => anyhow::bail!("unexpected decision: {other:?}"),
    }
}

async fn approve(
    run_id: &str,
    mode: Option<&str>,
    gate: Option<&str>,
    approver_override: Option<&str>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    paths::ensure_dir(&global)?;
    let runs_dir = global.join("runs");
    let store = Arc::new(rupu_orchestrator::RunStore::new(runs_dir));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();

    // On the blocking pool: the gate methods take the run lock.
    let gate_outcome = {
        let (rid, g, a) = (
            run_id.to_string(),
            gate.map(str::to_string),
            approver_override.map(str::to_string),
        );
        store
            .blocking(move |s| resolve_approve_gate(&s, &rid, g.as_deref(), a.as_deref()))
            .await?
    };
    let (awaited_step_id, approver, via_timeout) = match gate_outcome {
        ApproveGateOutcome::Approved {
            step_id,
            approver,
            via_timeout,
        } => (step_id, approver, via_timeout),
        ApproveGateOutcome::ExpiredRejected {
            step_id,
            reason,
            approver,
        } => {
            // A path-scoped run recorded the timeout's rejection for a
            // runner to apply (spec §7): prune its path, run its
            // `on_reject` chain, carry on with every other path.
            if pending_gate_decision(&store, run_id, &step_id) {
                let result = crate::resume::resume_decided(&store, &global, run_id, mode).await?;
                report_resumed_run(&result, &format!("applied gate `{step_id}`'s rejection"));
                return Ok(());
            }
            // I-36: run the cleanup chain unconditionally, not only when
            // `cheap_on_reject_chain_len` reports a non-empty chain — an
            // empty chain must still record the gate's rejected decision
            // (`run_reject_cleanup` itself already handles a zero-length
            // chain fine; `chain_len` is only used below to decide whether
            // to print "cleanup: N step(s) executed").
            match crate::resume::build_reject_cleanup_opts(
                &store, &global, run_id, &step_id, &reason, mode,
            )
            .await
            {
                Ok((opts, chain_len)) => {
                    match rupu_orchestrator::runner::run_reject_cleanup(
                        opts,
                        &step_id,
                        &reason,
                        "timeout",
                        Some(&approver),
                    )
                    .await
                    {
                        Ok(()) => {
                            if chain_len > 0 {
                                println!("cleanup: {chain_len} step(s) executed");
                            }
                        }
                        Err(e) => eprintln!("warning: on_reject cleanup chain errored: {e}"),
                    }
                }
                Err(e) => {
                    eprintln!(
                        "warning: could not load workflow for on_reject cleanup: {e} \
                         (run is already correctly rejected)"
                    );
                }
            }
            return Ok(());
        }
    };
    // Phase 2 — the resume — lives in `crate::resume::resume_run` so the
    // background session worker can resume an approved gate identically.
    // Only this gate's path is released: a sibling gate still parked stays
    // parked and approvable (spec §7). A runner already executing the run
    // (another gate's path) applies the approval itself — the resume then
    // hands off instead of starting a second runner.
    let outcome = crate::resume::resume_run(
        &store,
        &global,
        run_id,
        &awaited_step_id,
        mode,
        &approver,
        via_timeout,
    )
    .await?;
    report_resumed_run(
        &outcome.result,
        &format!("from step `{}`", outcome.awaited_step_id),
    );
    Ok(())
}

/// Whether run `run_id` holds a recorded, not-yet-applied decision on gate
/// `step_id` — a path-scoped decision a runner applies, as opposed to a
/// legacy reject that already finalized the run.
fn pending_gate_decision(store: &rupu_orchestrator::RunStore, run_id: &str, step_id: &str) -> bool {
    store
        .load(run_id)
        .is_ok_and(|r| r.pending_decision(step_id).is_some())
}

/// Print what a resume did — the steps it ran, then whether the run
/// finished or parked at gates again (each still decided on its own) — or,
/// when another runner was already executing the run, that it took the
/// decision instead. `what` completes "resumed run <id> …".
fn report_resumed_run(result: &rupu_orchestrator::OrchestratorRunResult, what: &str) {
    if let Some(pid) = result.handed_off_to {
        println!(
            "rupu: run {} is already executing (pid {pid}); that runner applies the decision",
            result.run_id
        );
        return;
    }
    println!("rupu: resumed run {} {what}", result.run_id);
    for sr in &result.step_results {
        if sr.run_id.is_empty() {
            continue;
        }
        println!(
            "rupu: step {} run {} -> {}",
            sr.step_id,
            sr.run_id,
            sr.transcript_path.display()
        );
    }
    match &result.awaiting {
        Some(info) if info.gates.len() > 1 => {
            println!();
            println!(
                "rupu: workflow paused again at {} gates (run {})",
                info.gates.len(),
                result.run_id
            );
            for g in &info.gates {
                println!(
                    "      `{}`: {}",
                    g.step_id,
                    g.prompt.as_deref().unwrap_or_default()
                );
            }
            println!(
                "      approve one with: rupu workflow approve {} --gate <STEP_ID>",
                result.run_id
            );
        }
        Some(info) => {
            println!();
            println!(
                "rupu: workflow paused again at step `{}` (run {})",
                info.step_id, result.run_id
            );
            println!("      prompt: {}", info.prompt);
            println!(
                "      approve with: rupu workflow approve {}",
                result.run_id
            );
        }
        None => {
            println!(
                "rupu: workflow run {} finished (inspect with: rupu workflow show-run {})",
                result.run_id, result.run_id
            );
        }
    }
}

/// Resume a terminal (`failed` / `cancelled` / `rejected`) run, or a
/// cooperatively-`paused` one, re-running only the agent runs that didn't
/// already succeed. Completed steps are skipped wholesale (their
/// `step_results.jsonl` rows are replayed into context); a
/// partially-completed fan-out step re-runs but its already-succeeded units
/// are replayed from the `unit_checkpoints.jsonl` instead of re-dispatched.
///
/// A `Paused` run additionally carries persisted mid-step seed transcripts
/// (`RunStore::read_paused_seeds`) when the pause landed inside linear
/// steps' agent turns (see `docs/superpowers/plans/2026-07-01-rupu-pause-resume-plan.md`
/// Task 4) — when present they seed `ResumeState::paused_steps` so each
/// paused step re-runs from where its agent left off instead of from
/// scratch. A step-boundary pause (no seed) just replays like a terminal
/// resume.
/// The resume's flip to `Running` found the run's status changed since it
/// was loaded as `original`: a cancel that landed in between must not be
/// resumed over (the run stays cancelled and does not start), and a run
/// another process resumed meanwhile must not run twice. Either way the
/// resume fails — a non-zero exit — naming what the run is now.
fn resume_refused_by_status_change(
    run_id: &str,
    original: rupu_orchestrator::RunStatus,
    current: &rupu_orchestrator::RunRecord,
) -> anyhow::Error {
    match current.status {
        rupu_orchestrator::RunStatus::Cancelled => anyhow::anyhow!(
            "run {run_id} was cancelled before it could resume{} (it was `{}` when loaded); not starting it",
            current
                .error_message
                .as_deref()
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default(),
            original.as_str()
        ),
        other => anyhow::anyhow!(
            "run {run_id} is now `{}` (it was `{}` when loaded); not resuming it",
            other.as_str(),
            original.as_str()
        ),
    }
}

/// Why a `--if-unfinished` resume — one `cp serve` spawned to serve a
/// request made while the run was unfinished — refuses a run that finished
/// since: retrying a finished run is an operator's call, made without the
/// flag (and a completed run is never resumed at all).
fn finished_since_request(run_id: &str, status: rupu_orchestrator::RunStatus) -> anyhow::Error {
    let retry = if status == rupu_orchestrator::RunStatus::Completed {
        String::new()
    } else {
        format!(" (retry it with `rupu workflow resume {run_id}`)")
    };
    anyhow::anyhow!(
        "run {run_id} already finished ({}) since this resume was requested — not resuming it{retry}",
        status.as_str()
    )
}

/// The record edit `resume_run` makes when it takes a run back: `Running`
/// under this process, with every leftover of the pause or terminal state
/// it came from cleared. A manual pause stores the paused step in
/// `awaiting_step_id` (with no prompt), and the web reads any
/// `awaiting_step_id` as a parked gate — leaving it set showed a phantom
/// "Awaiting approval" on a run that was running again.
///
/// The pending-resume marker goes too. Made under the run lock, at the
/// flip, this edit sees every marker recorded before it, and each one asks
/// for what this resume does — a web resume of the pause being resumed, or
/// a runner for gate decisions recorded on the run, which this resume's
/// runner applies — or is one a cancel or failure left behind (the resume
/// worker never lists a terminal run). Left on the running run, the worker
/// would pick it up when the run next parks and approve that gate as the
/// marker's actor. A marker recorded after the flip is for a later park and
/// stays. The claim is the worker's lease, left for it to give back.
fn mark_resumed(record: &mut rupu_orchestrator::runs::RunRecord, pid: u32) {
    record.status = rupu_orchestrator::RunStatus::Running;
    record.finished_at = None;
    record.error_message = None;
    record.cause = None;
    record.runner_pid = Some(pid);
    record.awaiting.clear();
    record.awaiting_step_id = None;
    record.approval_prompt = None;
    record.awaiting_since = None;
    record.expires_at = None;
    record.clear_resume_marker();
}

/// `rupu workflow resume` / `rupu run resume`: take a failed, cancelled,
/// rejected or paused run back (see the notes above on what is replayed). A
/// run left `Running` by a runner that has since died is reaped first.
///
/// Whatever agent attempt the dead runner left mid-flight is picked up rather
/// than started over — `recovery::discover` plans each interrupted step and
/// `for_each` unit as continued / recovered / restarted (recover-on-interrupt
/// spec §§3-4). `restart_interrupted` (`--restart-interrupted`) skips that
/// discovery, so every interrupted step and unit starts again from its prompt.
pub(crate) async fn resume_run(
    run_id: &str,
    mode: Option<&str>,
    plain: bool,
    if_unfinished: bool,
    restart_interrupted: bool,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    paths::ensure_dir(&global)?;
    let runs_dir = global.join("runs");
    let store = Arc::new(rupu_orchestrator::RunStore::new(runs_dir));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();

    let mut record = store.load(run_id).map_err(|e| match e {
        rupu_orchestrator::RunStoreError::NotFound(id) => {
            anyhow::anyhow!("run not found: {id}\n  hint: list runs with `rupu workflow runs`")
        }
        other => anyhow::anyhow!("load run record: {other}"),
    })?;

    // Guard: don't double-run an in-flight run, and don't re-run a
    // run that already completed.
    use rupu_orchestrator::RunStatus;
    // Gate decisions recorded on the run but not applied yet (spec §7) — a
    // web approve/reject the cp-serve resume worker hands here, or a
    // decision whose runner stopped before applying it. The runner applies
    // them (an approval releases its gate's path, a rejection prunes it)
    // and carries on with the rest of the run; a runner already executing
    // the run takes them instead.
    if matches!(
        record.status,
        RunStatus::AwaitingApproval | RunStatus::Running
    ) && !record.gate_decisions.is_empty()
    {
        let result = crate::resume::resume_decided(&store, &global, run_id, mode).await?;
        report_resumed_run(&result, "to apply its recorded gate decisions");
        return Ok(());
    }
    // A run still `Running`/`Pending` whose recorded runner process is dead
    // was killed mid-run (SIGKILL, OOM, a reboot) before it could mark itself
    // terminal. Nothing but `cp serve`'s sweep would, and the in-flight guard
    // below would refuse it until then — so reap it here, the same transition
    // the sweep makes (`Failed`, with its terminal event), and resume it. A
    // run whose runner is still alive is left alone and refused below. A
    // request's runner (`--if-unfinished`) leaves it be too: it would end the
    // run only to refuse it as finished, so it is refused as in flight,
    // untouched, for the operator's plain resume or the sweep to take over.
    if !if_unfinished && matches!(record.status, RunStatus::Running | RunStatus::Pending) {
        let now = chrono::Utc::now();
        let mut listed = record.clone();
        let (reaped, current) = store
            .blocking(move |s| {
                let reaped = s.reap_if_orphaned(&mut listed, now)?;
                Ok::<_, rupu_orchestrator::RunStoreError>((reaped, listed))
            })
            .await
            .map_err(|e| anyhow::anyhow!("reap crashed run: {e}"))?;
        if reaped {
            println!(
                "rupu: run {run_id} was left running by a runner that is no longer alive; marked it failed, resuming"
            );
        }
        record = current;
    }
    let original_status = record.status;
    match record.status {
        // A request's runner (`--if-unfinished`, spawned by `cp serve`)
        // that finds the run finished since the request never retries it.
        status if if_unfinished && status.is_terminal() => {
            return Err(finished_since_request(run_id, status));
        }
        RunStatus::Running | RunStatus::Pending => {
            anyhow::bail!(
                "run {run_id} is `{}` — refusing to resume an in-flight run (cancel it first with `rupu workflow cancel {run_id}`)",
                record.status.as_str()
            );
        }
        RunStatus::Completed => {
            anyhow::bail!("run {run_id} already completed — nothing to resume");
        }
        RunStatus::AwaitingApproval => {
            anyhow::bail!(
                "run {run_id} is awaiting approval — use `rupu workflow approve {run_id}` (or `reject`) instead of `resume`"
            );
        }
        // Resume applies to terminal failure states AND a cooperatively
        // paused run (non-terminal, but equally "not currently running").
        RunStatus::Failed | RunStatus::Rejected | RunStatus::Cancelled | RunStatus::Paused => {}
    }

    // Duplicate-execution guard. A cooperatively `Paused` run whose original
    // process is still alive has NOT honored the pause yet — the process
    // clears `runner_pid` only once it stops at a safe boundary and re-writes
    // the record as `Paused`. Re-launching now would spawn a SECOND process
    // racing the first over the same run dir (duplicate side effects). Refuse
    // until the original exits; the caller (operator or CP resume worker)
    // retries shortly. Terminal states (Failed/Rejected/Cancelled) carry
    // `runner_pid = None`, so this only fires for a still-stopping pause.
    if let Some(pid) = resume_blocked_by_live_runner(record.runner_pid, std::process::id()) {
        anyhow::bail!(
            "run {run_id} is still stopping (runner pid {pid} is live) — the pause hasn't taken effect yet; retry `rupu workflow resume {run_id}` shortly"
        );
    }

    // Clear any pause marker so the resumed run isn't immediately re-paused
    // by its own marker poller (see `spawn_pause_marker_poller`).
    if let Err(e) = store.clear_pause_marker(run_id) {
        tracing::warn!(run_id, error = %e, "failed to clear pause marker on resume");
    }

    // Rebuild context from disk: workflow YAML snapshot + prior step
    // results + per-unit fan-out checkpoints.
    let body = store
        .read_workflow_snapshot(run_id)
        .map_err(|e| anyhow::anyhow!("read workflow snapshot: {e}"))?;
    let workflow = Workflow::parse(&body)?;
    let prior_records = store
        .read_step_results(run_id)
        .map_err(|e| anyhow::anyhow!("read step results: {e}"))?;
    let prior_step_results: Vec<rupu_orchestrator::StepResult> = prior_records
        .iter()
        .map(rupu_orchestrator::StepResult::from)
        .collect();

    // Group the unit checkpoints by step_id, keeping only the units
    // that SUCCEEDED. Last write wins per index (a prior partial
    // re-run may have appended a fresh checkpoint for the same index).
    let checkpoints = store
        .read_unit_checkpoints(run_id)
        .map_err(|e| anyhow::anyhow!("read unit checkpoints: {e}"))?;
    let mut completed_units: BTreeMap<String, BTreeMap<usize, rupu_orchestrator::ItemResult>> =
        BTreeMap::new();
    let mut replayed_units = 0usize;
    for cp in &checkpoints {
        let per_step = completed_units.entry(cp.step_id.clone()).or_default();
        if cp.success {
            per_step.insert(
                cp.index,
                rupu_orchestrator::ItemResult {
                    index: cp.index,
                    item: cp.item.clone(),
                    sub_id: String::new(),
                    rendered_prompt: String::new(),
                    run_id: cp.run_id.clone(),
                    transcript_path: cp.transcript_path.clone(),
                    output: cp.output.clone(),
                    success: true,
                    is_fixer: false,
                    codename: cp.codename.clone(),
                    error: cp.error.clone(),
                    cause: cp.cause.clone(),
                },
            );
        } else {
            // A later failure for the same index supersedes an earlier
            // success only if it's the most recent record; the
            // append-order iteration here makes last-write-win natural.
            per_step.remove(&cp.index);
        }
    }
    // Steps that already appear as completed in step_results don't need
    // unit replay (they're skipped wholesale); drop their unit maps so
    // we only carry partially-completed fan-out steps.
    let done_step_ids: std::collections::BTreeSet<String> = prior_step_results
        .iter()
        .map(|s| s.step_id.clone())
        .collect();
    completed_units.retain(|step_id, units| {
        if done_step_ids.contains(step_id) {
            return false;
        }
        replayed_units += units.len();
        !units.is_empty()
    });

    // What the interrupted run left mid-flight: for every step and `for_each`
    // unit without a recorded result, look at its latest agent attempt's
    // transcript and plan to *continue* it, *recover* its finished answer, or
    // *restart* it (spec §3). `--restart-interrupted` skips this, so everything
    // restarts as resume always did. `completed_units` now holds only SUCCESS
    // checkpoints, which is exactly what discovery treats as settled: a unit
    // whose checkpoint failed is planned from its transcript (a unit killed by
    // SIGTERM checkpoints `success: false` yet is continuable).
    let recovery = if restart_interrupted {
        rupu_orchestrator::recovery::RecoveryPlans::default()
    } else {
        let settled_units: BTreeMap<String, BTreeMap<usize, ()>> = completed_units
            .iter()
            .map(|(step_id, units)| (step_id.clone(), units.keys().map(|i| (*i, ())).collect()))
            .collect();
        let (store, run_id, workflow, done_step_ids) = (
            Arc::clone(&store),
            run_id.to_string(),
            workflow.clone(),
            done_step_ids.clone(),
        );
        // Reads transcripts: off the async runtime.
        tokio::task::spawn_blocking(move || {
            rupu_orchestrator::recovery::discover(
                &store,
                &run_id,
                &workflow,
                &done_step_ids,
                &settled_units,
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("discover interrupted attempts: {e}"))?
    };

    // The engagement it was launched under (`--engagement-profile`),
    // resolved before the run is flipped back to running so a profile that
    // no longer resolves refuses the resume without touching the run.
    let engagement = crate::findings_opts::recorded_engagement(&global, &record)?;

    // Restore inputs, event, issue, workspace path from the record.
    let inputs_map: BTreeMap<String, String> = record.inputs.clone();
    let event = record.event.clone();
    let issue_payload = record.issue.clone();
    let issue_ref_text = record.issue_ref.clone();
    let workspace_path = record.workspace_path.clone();
    let transcripts = record.transcript_dir.clone();
    paths::ensure_dir(&transcripts)?;

    // Flip the persisted record back to Running and clear the prior
    // terminal markers so the runner's terminal-flip block at the end
    // updates it coherently. A compare-and-swap under the run lock, on the
    // blocking pool: it writes only while the record still has the status
    // it was loaded with, so a cancel (or another resume) that landed
    // since is not overwritten — and the run does not start.
    // A cooperative pause records the paused step in `awaiting_step_id`;
    // the legacy single-seed lookup below still needs it after the flip
    // clears it.
    let paused_step_id = record.awaiting_step_id.clone();
    let flipped = {
        let run_id = run_id.to_string();
        let pid = std::process::id();
        store
            .blocking(move |s| {
                s.modify_if_status(&run_id, original_status, |record| mark_resumed(record, pid))
            })
            .await
            .map_err(|e| anyhow::anyhow!("flip run to running: {e}"))?
    };
    let record = match flipped {
        Ok(record) => record,
        Err(current) => {
            return Err(resume_refused_by_status_change(
                run_id,
                original_status,
                &current,
            ))
        }
    };

    // Resolve project_root from the persisted workspace path so
    // agent/config discovery picks up the same `.rupu/` dir the
    // original run used.
    let project_root = paths::project_root_for(&workspace_path)?;

    // Standard wiring (mirrors `approve` above). The customer is the one the
    // run recorded (or recorded none); a run that predates customers uses
    // the launch's persisted lookup dir, else its workspace path
    // (`resume_config_paths`).
    let cfg_paths = crate::resume::resume_config_paths(
        &store,
        &global,
        run_id,
        rupu_transcript::Recorded::of(&record.customer),
        &workspace_path,
        project_root.as_deref(),
    )?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    let resolver = Arc::new(crate::accounts::resolver_for(&cfg));

    // Netflow capture for this resumed run — same reasoning as
    // `resume.rs::rebuild_opts_from_disk`: this run's linear steps share
    // `<transcripts>/<run_id>.jsonl`, matching `DefaultStepFactory`'s own
    // per-step ledger naming, so this registry's sink lands in the same
    // ledger every step's sink independently resolves to. It is finished
    // before the record turns terminal (`RootNetflow`).
    // A resumed run tees into the stream it was launched under: its link's
    // root, else its own already-begun stream (spec 2026-10-14 remote
    // netflow transport §N1; a host-side resume never writes a second
    // `begin`).
    let launch_link = store.read_launch_link(run_id);
    let netflow = crate::netflow_sink::for_run(
        &global,
        project_root.as_deref(),
        run_id,
        &transcripts.join(format!("{run_id}.jsonl")),
        crate::netflow_sink::root_stream(&global, launch_link.as_ref(), run_id),
    );
    let netflow_sink = netflow.sink.clone();
    let root_netflow = RootNetflow::arm(Arc::clone(&store), run_id, netflow);
    let mcp_registry =
        Arc::new(rupu_scm::Registry::discover(resolver.as_ref(), &cfg, netflow_sink).await);

    // The run's own launch mode unless one is given: a retried `readonly`
    // run stays `readonly` (the CP's resume worker passes the web resume's
    // mode explicitly). `resume_decided` reads it the same way.
    let permission_mode = rupu_tools::PermissionMode::parse(
        mode.or(record.permission_mode.as_deref()).unwrap_or("ask"),
    )?;

    // Hoisted above the dispatcher build (was created a few lines further
    // down, right before `opts`) so the sub-agent dispatcher can be handed a
    // clone of the same sink and emit `DispatchStarted` / `DispatchCompleted`
    // into the same `events.jsonl` the resumed run's opts carry.
    let event_sink_for_resume = {
        let events_path = global.join("runs").join(run_id).join("events.jsonl");
        match rupu_orchestrator::executor::JsonlSink::create(&events_path) {
            Ok(sink) => Some(Arc::new(sink) as Arc<dyn rupu_orchestrator::executor::EventSink>),
            Err(e) => {
                tracing::warn!(error = %e, "failed to open events.jsonl for resume; continuing without event sink");
                None
            }
        }
    };

    // The engagement the run was launched under (`--engagement-profile`),
    // shared by sub-agents, action steps and agent steps as at launch.
    let findings_base = rupu_coverage::FindingWriteOptions {
        engagement,
        ..crate::findings_opts::base_options(&global, &cfg.findings)
    };
    // Process-wide subprocess-capture backend, warmed off the async runtime
    // (its first call blocks).
    let net_capture = crate::netflow_sink::net_capture(&cfg.netflow).await;
    // Every agent this run starts — its steps and their sub-agents — is
    // assembled over this run's config, registry, engagement and capture
    // (W3); one construction with `workflow run` (R12).
    let runtime =
        rupu_orchestrator::WorkflowRuntime::new(rupu_orchestrator::WorkflowRuntimeInputs {
            context: rupu_runtime::assembly::AssemblyContext {
                global: global.clone(),
                project_root: project_root.clone(),
                config: cfg.clone(),
                // The recorded customer (or the looked-up one for an older run).
                customer: cfg_paths.customer_slug.clone(),
                resolver,
                scm: Some(Arc::clone(&mcp_registry)),
                findings: findings_base.clone(),
                net_capture: Some(net_capture),
                catalog: Some(Arc::new(rupu_orchestrator::FsCatalog::for_project_root(
                    &global,
                    project_root.as_deref(),
                ))),
            },
            workflow: workflow.clone(),
            run_id: run_id.to_string(),
            workspace: rupu_runtime::assembly::WorkspaceBinding {
                id: record.workspace_id.clone(),
                path: workspace_path.clone(),
            },
            store: Arc::clone(&store),
            events: event_sink_for_resume.clone(),
            mode: permission_mode,
            // The run's `## Run target`, as launched (R8).
            system_prompt_suffix: record.system_prompt_suffix.clone(),
            // A resumed run is never an agentiflow unit (workflow units
            // refuse gated workflows), so it keeps the workflow's own scope.
            scope_name_override: None,
            launcher: Some(Arc::new(rupu_launch::Launchers::local(&global, &cfg)?)),
            link: launch_link.clone(),
            // The root codename it was launched under, as recorded.
            codename: record.codename.as_deref().and_then(|c| c.parse().ok()),
        })?;
    let naming = runtime.naming;
    let runtime_action_services = runtime.action_services;
    let factory = runtime.factory;

    // A cooperatively-paused run may carry a persisted mid-step seed
    // transcript (written by `run_workflow` when a linear step's agent
    // paused mid-turn — see `RunStore::write_paused_seed`). Read + clear it
    // now, before the resumed run potentially pauses again and writes a
    // fresh one. `None`/empty for a step-boundary pause or a terminal
    // (Failed/Rejected/Cancelled) resume — those replay from
    // `step_results.jsonl` alone, same as today.
    let (reason, paused_steps) = if original_status == RunStatus::Paused {
        // Distinguish "no sidecar" (a step-boundary pause — expected empty)
        // from a real read/parse failure of an existing seed.
        // `read_paused_seeds` returns no seeds for missing files and an
        // `Err` only for an IO/JSON failure; surface the latter loudly rather
        // than silently resuming from scratch and dropping mid-step
        // transcripts. Several seeds when a DAG run's manual-pause drain
        // caught concurrent steps pausing together; a run paused by an
        // older binary falls back to its single seed + `awaiting_step_id`.
        let seeds = match store.read_paused_seeds(run_id, paused_step_id.as_deref()) {
            Ok(seeds) => seeds,
            Err(e) => {
                tracing::warn!(
                    run_id,
                    error = %e,
                    "failed to read persisted paused-step seeds; resuming from the step boundary without the mid-step transcripts (the paused steps will re-run from their prompts)"
                );
                Default::default()
            }
        };
        if let Err(e) = store.clear_paused_seed(run_id) {
            tracing::warn!(run_id, error = %e, "failed to clear persisted paused-step seed");
        }
        let paused_steps = seeds
            .into_iter()
            .filter(|ps| !ps.seed_messages.is_empty())
            .collect();
        (rupu_orchestrator::PauseReason::Manual, paused_steps)
    } else {
        (rupu_orchestrator::PauseReason::Approval, Vec::new())
    };

    let already_done_steps: Vec<String> = done_step_ids.iter().cloned().collect();
    let resume = rupu_orchestrator::ResumeState {
        run_id: run_id.to_string(),
        prior_step_results,
        approved_step_id: String::new(),
        completed_units,
        reason,
        paused_steps,
        rejected_reason: None,
        recovery,
        ..Default::default()
    };

    // Clone the workflow for the live view before `opts` consumes it.
    let view_workflow = workflow.clone();

    let unit_dispatcher = build_dispatcher_if_needed(
        &workflow,
        &global,
        project_root.as_deref(),
        Arc::clone(&store),
        cfg.pricing.clone(),
    );

    // Same cooperative-pause delivery as a fresh run: hand the resumed
    // (possibly detached) process a token + marker poller so it can be
    // paused again. The marker was cleared above, so the poller starts
    // clean.
    let pause_token = tokio_util::sync::CancellationToken::new();
    let pause_poller =
        spawn_pause_marker_poller(Arc::clone(&store), run_id.to_string(), pause_token.clone());

    let opts = OrchestratorRunOpts {
        run_step: run_step_policy_for(permission_mode, &cfg, workspace_path.clone()),
        workflow,
        inputs: inputs_map,
        workspace_id: record.workspace_id.clone(),
        workspace_path,
        transcript_dir: transcripts,
        factory,
        event,
        issue: issue_payload,
        issue_ref: issue_ref_text,
        run_store: Some(store),
        workflow_yaml: Some(body),
        resume_from: Some(resume),
        run_id_override: None,
        strict_templates: false,
        event_sink: event_sink_for_resume,
        unit_dispatcher,
        action_services: Some(runtime_action_services),
        pause: Some(pause_token.clone()),
        naming: Some(naming),
    };

    println!("rupu: resuming run {run_id}");
    if already_done_steps.is_empty() {
        println!("      no completed steps to skip; re-running from the start");
    } else {
        println!(
            "      skipping {} already-completed step(s): {}",
            already_done_steps.len(),
            already_done_steps.join(", ")
        );
    }
    if replayed_units > 0 {
        println!(
            "      replaying {replayed_units} already-succeeded fan-out unit(s) from disk; only failed/missing units re-run"
        );
    }
    // One line per step discovery planned something for, e.g.
    // `each: 1 continued · 1 recovered · 1 restarted`.
    if let Some(plans) = opts.resume_from.as_ref().map(|r| &r.recovery) {
        let summary = plans.summary();
        for (step_id, counts) in &summary {
            println!("      {step_id}: {counts}");
        }
        if !summary.is_empty() {
            println!("      (resume with --restart-interrupted to start these over instead)");
        }
    }

    // Open the same live three-zone view on resume (same gate as `run`).
    // The view seeds step status live from `events.jsonl` going forward:
    // resumed steps emit `StepSkipped`, re-run units emit `UnitStarted` /
    // `UnitCompleted`, so the spine fills in as the run progresses. We do
    // NOT pre-seed prior ✓ from the run-store into the view here (the events
    // stream re-establishes status as it replays, and the view ignores the
    // previous generation's replayed terminal event).
    let outcome = if live_view_enabled(io::stdout().is_terminal(), plain) {
        run_workflow_with_live_view(
            opts,
            view_workflow,
            global.join("runs"),
            run_id.to_string(),
            cfg.pricing.clone(),
        )
        .await
    } else {
        Box::pin(run_workflow(opts)).await
    };
    root_netflow.finish_leftover().await;
    let result = match outcome {
        Ok(result) => result,
        Err(e) => {
            // A runner `Err` (agent / render / action failure) leaves a Failed
            // run on disk; print the summary before the error propagates.
            print_completion_summary(&global.join("runs"), run_id, &cfg.pricing);
            return Err(e.into());
        }
    };
    // The resumed run has finished (terminal or paused again); stop the
    // marker poller so it doesn't outlive the run.
    pause_poller.abort();
    for sr in &result.step_results {
        if sr.run_id.is_empty() {
            continue;
        }
        println!(
            "rupu: step {} run {} -> {}",
            sr.step_id,
            sr.run_id,
            sr.transcript_path.display()
        );
    }
    // Shared completion summary (same block `run` prints) after the per-step
    // lines. It supersedes the legacy closing lines below — the paused form
    // carries the gate prompt + approve/reject commands, the finished form the
    // `show-run` pointer — so those are only a fallback for a run dir whose
    // `run.json` can't be read (nothing to summarize), never printed alongside.
    if !print_completion_summary(&global.join("runs"), &result.run_id, &cfg.pricing) {
        match &result.awaiting {
            Some(info) => {
                println!();
                println!(
                    "rupu: workflow paused at step `{}` (run {})",
                    info.step_id, result.run_id
                );
                println!("      prompt: {}", info.prompt);
                println!(
                    "      approve with: rupu workflow approve {}",
                    result.run_id
                );
            }
            None => {
                println!(
                    "rupu: workflow run {} finished (inspect with: rupu workflow show-run {})",
                    result.run_id, result.run_id
                );
            }
        }
    }
    Ok(())
}

/// Outcome of [`resolve_reject_gate`] — phase 1 of `reject` (Task 5b-2a).
#[derive(Debug)]
struct RejectGateOutcome {
    step_id: String,
    reason: String,
    /// spec §3.1's `via` attribution: `"timeout"` when the gate's own
    /// `on_timeout: reject` policy had already fired before this operator
    /// reject landed, `"human"` for a genuine operator decision.
    via: &'static str,
    /// I-36: the rejecting operator's identity, threaded into
    /// `run_reject_cleanup`'s `approver` argument.
    approver: String,
}

/// Phase 1 of `reject` (Task 5b-2a): the `via`-attribution pre-check +
/// `store.reject_gate` call + friendly error mapping, split out of
/// `reject` itself so it's unit-testable without the async on_reject
/// cleanup wiring. `gate: None` is the legacy sole-gate case; `gate:
/// Some(id)` targets that gate, leaving any other parked gate untouched.
fn resolve_reject_gate(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
    reason: Option<&str>,
    gate: Option<&str>,
) -> anyhow::Result<RejectGateOutcome> {
    let approver = whoami::username();
    let reason_str = reason.unwrap_or("rejected by operator");

    // `store.reject_gate()` treats a gate that already timed out with
    // `on_timeout: reject` identically to an explicit operator reject
    // (both return `Ok(ApprovalDecision::Rejected { .. })`) — it has no
    // way to tell this caller which one actually happened. Detect it
    // here, before the library call, purely to attribute the gate
    // output's `via` correctly (spec §3.1): "timeout" when the policy
    // already fired, "human" for a genuine operator decision. Task
    // 5b-2a: check the TARGETED gate's own overdue-ness/policy (falling
    // back to the compat-mirrored first gate when `--gate` is omitted).
    let via = if let Ok(record) = store.load(run_id) {
        let target_step_id = gate
            .map(str::to_string)
            .or_else(|| record.awaiting_step_id.clone());
        match target_step_id {
            Some(step_id) => {
                let gate_expires_at = record
                    .awaiting_gates()
                    .into_iter()
                    .find(|g| g.step_id == step_id)
                    .and_then(|g| g.expires_at);
                let overdue = record.status == rupu_orchestrator::RunStatus::AwaitingApproval
                    && gate_expires_at.is_some_and(|exp| chrono::Utc::now() > exp);
                if overdue
                    && gate_on_timeout_for_step(store, &record, &step_id)
                        == Some(rupu_orchestrator::TimeoutAction::Reject)
                {
                    println!(
                        "rupu: gate `{step_id}` timed out with on_timeout: reject — \
                         already auto-rejected"
                    );
                    "timeout"
                } else {
                    "human"
                }
            }
            None => "human",
        }
    } else {
        "human"
    };

    // Library call replaces inline load + expire-check + status check +
    // mutate + update.
    match store.reject_gate(run_id, &approver, reason_str, chrono::Utc::now(), gate) {
        Ok(rupu_orchestrator::ApprovalDecision::Rejected {
            step_id, reason, ..
        }) => Ok(RejectGateOutcome {
            step_id,
            reason,
            via,
            approver,
        }),
        Err(rupu_orchestrator::ApprovalError::Expired(msg)) => {
            anyhow::bail!("approval expired before it was acted on — {msg}");
        }
        Err(rupu_orchestrator::ApprovalError::NotAwaiting(s)) => {
            anyhow::bail!(
                "run is `{s}`, not `awaiting_approval` — only paused runs can be rejected",
            );
        }
        Err(rupu_orchestrator::ApprovalError::NotFound(id)) => {
            anyhow::bail!(
                "run not found: {id}\n  hint: \
                 list paused runs with `rupu workflow runs --status awaiting_approval`"
            );
        }
        Err(rupu_orchestrator::ApprovalError::AmbiguousGate { run_id, candidates }) => {
            anyhow::bail!(ambiguous_gate_message("reject", &run_id, &candidates));
        }
        Err(rupu_orchestrator::ApprovalError::GateNotFound { run_id, step_id }) => {
            anyhow::bail!(
                "gate `{step_id}` is not awaiting approval on run `{run_id}` — check \
                 `rupu workflow show-run {run_id}` for the currently parked gate ids"
            );
        }
        Err(rupu_orchestrator::ApprovalError::GateAlreadyDecided {
            run_id,
            step_id,
            verdict,
        }) => {
            anyhow::bail!(
                "gate `{step_id}` on run `{run_id}` was already {} — that decision stands \
                 (`rupu workflow resume {run_id}` applies it if nothing is running the run)",
                verdict.as_str()
            );
        }
        Err(e) => Err(anyhow::anyhow!("reject: {e}")),
        Ok(other) => anyhow::bail!("unexpected decision: {other:?}"),
    }
}

async fn reject(run_id: &str, reason: Option<&str>, gate: Option<&str>) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();

    let RejectGateOutcome {
        step_id: rejected_step_id,
        reason: rejected_reason,
        via,
        approver,
    } = {
        // On the blocking pool: the gate methods take the run lock.
        let (rid, re, g) = (
            run_id.to_string(),
            reason.map(str::to_string),
            gate.map(str::to_string),
        );
        store
            .blocking(move |s| resolve_reject_gate(&s, &rid, re.as_deref(), g.as_deref()))
            .await?
    };
    // A path-scoped run (spec §7) recorded the rejection for a runner to
    // apply: only the gate's own path is pruned and its `on_reject` chain
    // runs, while every other path — a sibling's, or a join it shares —
    // carries on, and other parked gates stay approvable. Resume it so the
    // runner does that now (or hand it to the runner already executing it).
    if pending_gate_decision(&store, run_id, &rejected_step_id) {
        println!("rupu: gate `{rejected_step_id}` rejected on run {run_id}");
        let result = crate::resume::resume_decided(&store, &global, run_id, None).await?;
        report_resumed_run(
            &result,
            &format!("to apply gate `{rejected_step_id}`'s rejection"),
        );
        return Ok(());
    }
    // Task 5b-2a: rejecting one gate of a still-parked multi-gate set
    // leaves the run `AwaitingApproval` (the other gates stay parked) —
    // "marked rejected" only holds once the set is empty and the run
    // itself flipped terminal.
    match store.load(run_id) {
        Ok(rec) if rec.status == rupu_orchestrator::RunStatus::AwaitingApproval => {
            println!(
                "rupu: gate `{rejected_step_id}` rejected on run {run_id}; {} other gate(s) \
                 still awaiting approval",
                rec.awaiting.len()
            );
        }
        _ => println!("rupu: run {run_id} marked rejected"),
    }

    // The run is already correctly `Rejected` at this point (the library
    // call above is what finalized it) — a cleanup-load failure is warned,
    // never turned into a command error.
    //
    // I-36: run this unconditionally, not only when
    // `cheap_on_reject_chain_len` reports a non-empty `on_reject:` chain —
    // `run_reject_cleanup` is the ONLY caller of `emit_gate_result`, so an
    // empty chain must still reach it to record the gate's rejected
    // decision (reason + actor). `on_reject` chains being optional is not
    // a reason to skip recording that the gate WAS rejected.
    match crate::resume::build_reject_cleanup_opts(
        &store,
        &global,
        run_id,
        &rejected_step_id,
        &rejected_reason,
        None,
    )
    .await
    {
        Ok((opts, chain_len)) => {
            match rupu_orchestrator::runner::run_reject_cleanup(
                opts,
                &rejected_step_id,
                &rejected_reason,
                via,
                Some(&approver),
            )
            .await
            {
                Ok(()) => {
                    if chain_len > 0 {
                        println!("cleanup: {chain_len} step(s) executed");
                    }
                    // I-35: the chain just ran synchronously — clear
                    // the pending-cleanup marker `reject_gate` may
                    // have set so the `cp serve` gate sweep doesn't
                    // run it again on its next tick. Best-effort: a
                    // clear failure is warned, not fatal (the run is
                    // already correctly rejected either way).
                    let cleared = {
                        let id = run_id.to_string();
                        store.blocking(move |s| s.clear_reject_cleanup(&id)).await
                    };
                    if let Err(e) = cleared {
                        eprintln!("warning: could not clear on_reject cleanup marker: {e}");
                    }
                }
                Err(e) => eprintln!("warning: on_reject cleanup chain errored: {e}"),
            }
        }
        Err(e) => {
            eprintln!(
                "warning: could not load workflow for on_reject cleanup: {e} \
                 (run is already correctly rejected)"
            );
        }
    }
    Ok(())
}

async fn cancel(run_id: &str) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();
    let outcome = cancel_with_store(&store, run_id, "cancelled by operator").await?;
    match outcome {
        CancelOutcome::RejectedAwaitingApproval => {
            println!("rupu: cancelled paused run {run_id}");
        }
        CancelOutcome::MarkedCancelled { pid, was_running } => match (pid, was_running) {
            (Some(pid), true) => {
                println!("rupu: cancelled run {run_id} (sent TERM to pid {pid})");
            }
            (Some(pid), false) => {
                println!("rupu: marked run {run_id} cancelled (pid {pid} was not running)");
            }
            (None, _) => {
                println!("rupu: marked run {run_id} cancelled");
            }
        },
    }
    Ok(())
}

/// Delegates to the canonical [`rupu_orchestrator::RunStore::cancel`]
/// (Pending/Running → `Cancelled` with a SIGTERM to a live runner pid;
/// AwaitingApproval → reject; terminal → error). Maps the library's
/// [`CancelError`] onto an `anyhow::Error` with the same user-facing
/// message shape the CLI printed before.
/// `RunStore::cancel` on the blocking pool (it waits, bounded, for the run
/// lock), with its errors mapped for the operator.
async fn cancel_with_store(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
    reason: &str,
) -> anyhow::Result<CancelOutcome> {
    let (id, reason, approver) = (run_id.to_string(), reason.to_string(), whoami::username());
    store
        .blocking(move |s| s.cancel(&id, &approver, &reason, chrono::Utc::now()))
        .await
        .map_err(|e| match e {
            CancelError::AlreadyTerminal(status) => {
                anyhow::anyhow!("run {run_id} is already terminal ({})", status.as_str())
            }
            CancelError::NotFound(_) => anyhow::anyhow!("load run record: {e}"),
            CancelError::Store(_) => anyhow::anyhow!("cancel run: {e}"),
        })
}

/// Cooperatively pause a `Pending`/`Running` run: flips the persisted record
/// to `Paused` ([`rupu_orchestrator::RunStore::pause`]) then writes the
/// pause marker ([`rupu_orchestrator::RunStore::set_pause_marker`]) that a
/// *detached* `rupu workflow run <id>` subprocess polls (~every 250ms) to
/// cooperatively stop at its next safe boundary.
///
/// This is the exact mechanism `LocalHostConnector::pause_run` uses
/// in-process; exposing it as a bare CLI command gives the SSH transport a
/// one-shot remote command to reach it (mirrors how `rupu workflow cancel`
/// gives `cancel_run` its remote reach) — see
/// `docs/superpowers/plans/2026-07-01-rupu-pause-resume-plan.md` Task 5.
///
/// `pub(crate)` so `rupu run pause <run_id>` (Task 7,
/// `crate::cmd::run::RunCommand::Pause`) can delegate here directly —
/// same primitive, same user-facing message, no parallel implementation.
pub(crate) async fn pause(run_id: &str) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();
    pause_with_store(&store, run_id).await?;
    println!(
        "rupu: pause requested for run {run_id} (resume with `rupu workflow resume {run_id}`)"
    );
    Ok(())
}

/// Delegates to [`rupu_orchestrator::RunStore::pause`] (Pending/Running →
/// `Paused`; already-paused/awaiting-approval → `PauseError::NotRunning`;
/// terminal → `PauseError::AlreadyTerminal`), then writes the pause marker
/// so a detached runner process cooperatively stops at its next safe
/// boundary. Maps the library's [`PauseError`] onto an `anyhow::Error` with
/// a stable user-facing message shape (mirrors `cancel_with_store`).
///
/// `pub(crate)` so the live-run view's Esc handler
/// ([`crate::output::live_run`], Task 7) can request a pause for the run
/// it is tailing using the exact same primitive, without going through
/// `pause`'s stdout `println!` (which would corrupt the alt-screen).
///
/// The store pauses under the run lock (a cancel that lands meanwhile is
/// refused, never overwritten), whose bounded wait blocks its thread — so
/// the pause runs on the blocking pool.
pub(crate) async fn pause_with_store(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now();
    let id = run_id.to_string();
    store
        .blocking(move |s| s.pause(&id, now))
        .await
        .map_err(|e| match e {
            PauseError::AlreadyTerminal(status) => {
                anyhow::anyhow!("run {run_id} is already terminal ({})", status.as_str())
            }
            PauseError::NotRunning(status) => {
                anyhow::anyhow!(
                    "run {run_id} is `{}` — only a running run can be paused",
                    status.as_str()
                )
            }
            PauseError::NotFound(_) => anyhow::anyhow!("load run record: {e}"),
            PauseError::NotPausable(_) => anyhow::anyhow!("cannot pause run {run_id}: {e}"),
            PauseError::Store(_) => anyhow::anyhow!("pause run: {e}"),
        })?;
    // Deliver the pause to the detached runner process via the marker.
    store
        .set_pause_marker(run_id)
        .map_err(|e| anyhow::anyhow!("set pause marker: {e}"))
}

async fn archive_run(run_id: &str) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();
    store.archive(run_id)?;
    println!("archived run {run_id}");
    Ok(())
}

async fn restore_run(run_id: &str) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();
    store.restore(run_id)?;
    println!("restored run {run_id}");
    Ok(())
}

async fn delete_run(run_id: &str, force: bool) -> anyhow::Result<()> {
    if !force {
        anyhow::bail!("run delete requires --force");
    }
    let global = paths::global_dir()?;
    let store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let run_id = resolve_run_fragment(&store, run_id)?;
    let run_id = run_id.as_str();
    delete_run_with_store(&store, run_id)?;
    println!("deleted run {run_id}");
    Ok(())
}

/// Shared guard+delete for `rupu workflow delete-run`: refuses a non-terminal
/// run even under `--force` — `--force` only skips the "did you mean it"
/// confirmation this command otherwise requires (see the bail above); it was
/// never meant to authorize deleting a live run's directory out from under
/// the process still writing to it. Mirrors
/// `rupu_cp::api::runs::delete_run_checked`'s guard exactly, so this CLI verb
/// and the CP's local branch never diverge — and, by extension, neither does
/// the SSH `HostConnector::delete_run` path, which shells this exact command
/// one hop removed (`crates/rupu-cp/src/host/ssh.rs`'s `delete_run`).
///
/// `pub(crate)` so tests can drive it against a temp `RunStore` directly,
/// the same shape as `cancel_with_store`/`pause_with_store` above.
pub(crate) fn delete_run_with_store(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
) -> anyhow::Result<()> {
    if let Ok(rec) = store.load(run_id) {
        if !rec.status.is_terminal() {
            anyhow::bail!(
                "run {run_id} is not terminal ({}) — cancel it first",
                rec.status.as_str()
            );
        }
    }
    store.delete(run_id)?;
    Ok(())
}

pub(crate) fn locate_workflow_in(
    global: &Path,
    project_root: Option<&Path>,
    name: &str,
) -> anyhow::Result<PathBuf> {
    rupu_workspace::locate_workflow(global, project_root, name)
        .ok_or_else(|| anyhow::anyhow!("workflow not found: {name}"))
}

fn locate_workflow(name: &str) -> anyhow::Result<PathBuf> {
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    let global = paths::global_dir()?;
    locate_workflow_in(&global, project_root.as_deref(), name)
}

/// Lightweight outcome surface for [`run_by_name`] callers (the
/// webhook receiver in particular) that need to know the run-id and
/// whether the run paused at an approval gate. The full per-step
/// result list is intentionally excluded — it's heavy and the
/// callers can fetch it via the run-store if they care.
#[derive(Debug, Clone, Default)]
pub struct RunOutcomeSummary {
    pub run_id: String,
    pub awaiting_step_id: Option<String>,
    pub artifact_manifest_path: Option<PathBuf>,
    pub backend_id: Option<String>,
    pub worker_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExecutionWorkerContext {
    pub worker_id: String,
    pub kind: WorkerKind,
    pub name: String,
}

#[derive(Clone)]
pub struct ExplicitWorkflowRunContext {
    pub project_root: Option<PathBuf>,
    pub workspace_path: PathBuf,
    /// The directory the run was launched from, for the customer lookup,
    /// when it differs from `workspace_path` — e.g. a run target cloned to
    /// a temp dir. `None` looks the customer up from `workspace_path`.
    pub customer_dir: Option<PathBuf>,
    pub workspace_id: String,
    pub inputs: Vec<(String, String)>,
    pub mode: String,
    pub invocation_source: RunTriggerSource,
    pub event: Option<serde_json::Value>,
    pub issue: Option<serde_json::Value>,
    pub issue_ref: Option<String>,
    pub system_prompt_suffix: Option<String>,
    pub attach_ui: bool,
    pub run_id_override: Option<String>,
    pub strict_templates: bool,
    pub run_envelope_template: Option<RunEnvelopeTemplate>,
    pub worker: Option<ExecutionWorkerContext>,
    pub live_event_hook: Option<crate::output::workflow_printer::LiveWorkflowEventHook>,
    pub shared_printer: Option<Arc<Mutex<crate::output::LineStreamPrinter>>>,
    pub live_view: LiveViewMode,
    /// Force the plain line printer (the `--plain` opt-out). When the
    /// run is non-interactive this is irrelevant (the line printer is
    /// always used); on a tty it disables the default live graph view.
    pub plain: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RunEnvelopeTemplate {
    pub repo_ref: Option<String>,
    pub wake_id: Option<String>,
    pub event_id: Option<String>,
    pub backend: Option<String>,
    pub workspace_strategy: Option<String>,
    pub autoflow_name: Option<String>,
    pub autoflow_claim_id: Option<String>,
    pub autoflow_priority: Option<i32>,
    pub requested_worker: Option<String>,
    pub target: Option<String>,
    pub correlation: Option<RunCorrelation>,
}

struct LocalWorktreeBackend;

impl ExecutionBackend for LocalWorktreeBackend {
    fn id(&self) -> &'static str {
        "local_worktree"
    }

    fn can_execute(&self, envelope: &RunEnvelope) -> bool {
        matches!(
            envelope.execution.backend.as_deref(),
            None | Some("local_worktree") | Some("local_checkout")
        )
    }
}

/// Public wrapper around the workflow-run pipeline so other
/// subcommands (notably `rupu cron tick` and the webhook receiver)
/// can invoke a workflow by name without going through the clap
/// layer. Same behavior as `rupu workflow run <name>`. The optional
/// `event` argument carries the SCM-vendor JSON payload that
/// triggered the run (when applicable); it lands as `{{event.*}}`
/// bindings in step prompts and `when:` filters.
pub async fn run_by_name(
    name: &str,
    inputs: Vec<(String, String)>,
    mode: Option<&str>,
    event: Option<serde_json::Value>,
) -> anyhow::Result<RunOutcomeSummary> {
    run_with_outcome(
        None,
        Some(name),
        None,
        inputs,
        mode,
        event,
        false,
        None,
        None,
        false,
        FleetRunOverlay::default(),
    )
    .await
}

/// Variant of [`run_by_name`] that pins the run-id. Used by the
/// `rupu cron tick` polled-events tier, which derives a deterministic
/// id (`evt-<workflow>-<vendor>-<delivery>`) so re-delivered or
/// re-polled events don't double-fire. On collision, the underlying
/// `RunStore::create` returns `AlreadyExists`; this wrapper surfaces
/// that as `Err(...)` and the caller logs + skips.
pub async fn run_by_name_with_run_id(
    name: &str,
    inputs: Vec<(String, String)>,
    mode: Option<&str>,
    event: Option<serde_json::Value>,
    run_id: String,
) -> anyhow::Result<RunOutcomeSummary> {
    run_with_outcome(
        None,
        Some(name),
        None,
        inputs,
        mode,
        event,
        false,
        Some(run_id),
        None,
        false,
        FleetRunOverlay::default(),
    )
    .await
}

/// Run a specific workflow file using the same execution pipeline as
/// `rupu workflow run`, but with an explicit workflow path and
/// workspace context. Used by repo-aware webhook dispatch, where the
/// candidate workflow may live in a tracked checkout outside the
/// server's current working directory.
pub async fn run_by_path(
    workflow_path: PathBuf,
    project_root: Option<PathBuf>,
    workspace_path: PathBuf,
    inputs: Vec<(String, String)>,
    mode: Option<&str>,
    event: Option<serde_json::Value>,
) -> anyhow::Result<RunOutcomeSummary> {
    run_path_with_outcome(
        workflow_path,
        project_root,
        workspace_path,
        inputs,
        mode,
        event,
        false,
        None,
        None,
        None,
    )
    .await
}

/// Authenticated receiver-only entry. The capability cannot be deserialized from JSON.
pub(super) async fn run_by_path_with_webhook(
    workflow_path: PathBuf,
    project_root: Option<PathBuf>,
    workspace_path: PathBuf,
    event: serde_json::Value,
    origin: rupu_webhook::VerifiedWebhookMatch,
) -> anyhow::Result<RunOutcomeSummary> {
    run_path_with_outcome(
        workflow_path,
        project_root,
        workspace_path,
        Vec::new(),
        None,
        Some(event),
        false,
        None,
        None,
        Some(origin),
    )
    .await
}

/// Public wrapper for `rupu issues run <name> <ref>` and similar
/// callers that need to invoke a workflow with a specific
/// run-target string. Same UI semantics as `rupu workflow run`
/// (interactive line-stream by default) so the issue-targeted run
/// looks identical to the user.
pub async fn run_by_target(name: &str, target: &str, mode: Option<&str>) -> anyhow::Result<()> {
    run(
        None,
        Some(name),
        Some(target),
        Vec::new(),
        mode,
        None,
        None,
        false,
        None,
        FleetRunOverlay::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run(
    file: Option<&Path>,
    name: Option<&str>,
    target: Option<&str>,
    inputs: Vec<(String, String)>,
    mode: Option<&str>,
    event: Option<serde_json::Value>,
    view: Option<LiveViewMode>,
    plain: bool,
    run_id: Option<String>,
    overlay: FleetRunOverlay,
) -> anyhow::Result<()> {
    run_with_outcome(
        file, name, target, inputs, mode, event, true, run_id, view, plain, overlay,
    )
    .await
    .map(|_| ())
}

/// Same as [`run`] but returns a [`RunOutcomeSummary`] so non-CLI
/// callers (the webhook receiver) can surface run-id + pause state.
/// `run` itself thin-wraps this and discards the value.
///
/// The workflow comes from `file` when given (a path outside the catalog,
/// `rupu workflow run --file`; the run's name is the parsed `name:`),
/// otherwise from the catalog entry `name`.
#[allow(clippy::too_many_arguments)]
async fn run_with_outcome(
    file: Option<&Path>,
    name: Option<&str>,
    target: Option<&str>,
    inputs: Vec<(String, String)>,
    mode: Option<&str>,
    event: Option<serde_json::Value>,
    attach_ui: bool,
    run_id_override: Option<String>,
    view: Option<LiveViewMode>,
    plain: bool,
    overlay: FleetRunOverlay,
) -> anyhow::Result<RunOutcomeSummary> {
    let (path, body) = match file {
        Some(f) => {
            let body = std::fs::read_to_string(f)
                .map_err(|e| anyhow::anyhow!("--file {}: {e}", f.display()))?;
            // Absolute, so the run record's `source_path` stays meaningful
            // after the run's own working-directory changes.
            (std::env::current_dir()?.join(f), body)
        }
        None => {
            let name = name.ok_or_else(|| anyhow::anyhow!("workflow name required"))?;
            let p = locate_workflow(name)?;
            let body = std::fs::read_to_string(&p)?;
            (p, body)
        }
    };
    let mut workflow = Workflow::parse(&body).map_err(|e| match file {
        Some(f) => anyhow::anyhow!("--file {}: {e}", f.display()),
        None => anyhow::Error::new(e),
    })?;
    if let Some(id) = &overlay.workflow_name {
        workflow.name = id.clone();
    }
    // A file-sourced workflow is named by its own `name:` (or the catalog id
    // its launcher looked it up under); a catalog one by the name it was
    // looked up under.
    let name: String = match (file, name) {
        (None, Some(n)) => n.to_string(),
        _ => workflow.name.clone(),
    };
    let name = name.as_str();

    let global = paths::global_dir()?;
    paths::ensure_dir(&global)?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;

    // Workspace upsert (mirrors `rupu run`).
    let ws_store = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    };
    let ws = rupu_workspace::upsert(&ws_store, &pwd)?;
    if let Err(err) = crate::cmd::repos::auto_track_checkout(&global, &pwd) {
        warn!(path = %pwd.display(), error = %err, "failed to auto-track checkout");
    }

    // Resolve config (global + customer + project) so Registry::discover
    // can read [scm] platform settings, and so the credential resolver
    // below knows this run's declared accounts.
    let cfg_paths = paths::config_paths(&global, project_root.as_deref(), &pwd)?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;

    // Credential resolver (shared across all steps in this workflow run).
    let resolver = Arc::new(crate::accounts::resolver_for(&cfg));
    let live_view = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, false, None, None, view).live_view;

    // Mint this run's id NOW (rather than letting `execute_workflow_
    // invocation` do it further down the call chain) so the SCM registry
    // built just below — and every step's own sink, resolved later from
    // the SAME id — land in one ledger for this run. Threaded through as
    // `run_id_override` so `execute_workflow_invocation` uses this exact
    // id instead of minting a second, different one.
    let run_id = run_id_override
        .clone()
        .unwrap_or_else(|| format!("run_{}", Ulid::new()));
    // A coordinator-launched root (`--run-id`, no `--launch-*` link) begins
    // its netflow stream before any flow is recorded; every step and unit
    // then tees into it (spec 2026-10-14 remote netflow transport §N1).
    if run_id_override.is_some() && overlay.link.is_none() {
        crate::netflow_sink::start_root_stream(&global, &run_id);
    }
    let transcripts_dir = paths::transcripts_dir(&global, project_root.as_deref());
    let netflow = crate::netflow_sink::for_run(
        &global,
        project_root.as_deref(),
        &run_id,
        &transcripts_dir.join(format!("{run_id}.jsonl")),
        crate::netflow_sink::root_stream(&global, overlay.link.as_ref(), &run_id),
    );
    let netflow_sink = netflow.sink.clone();
    // Finished before the run's record turns terminal, with the one
    // `execute_workflow_invocation` builds for the same run.
    let root_netflow = RootNetflow::arm(
        Arc::new(rupu_orchestrator::RunStore::new(global.join("runs"))),
        &run_id,
        netflow,
    );

    // Build the SCM/issue registry once for the entire workflow run.
    // Cheap when no platforms are configured; missing credentials are
    // skipped with INFO logs.
    let mcp_registry =
        Arc::new(rupu_scm::Registry::discover(resolver.as_ref(), &cfg, netflow_sink).await);

    // Parse the workflow-level target (if any) and derive a system-prompt
    // suffix that each step prepends. Clone-to-tmpdir for Repo/Pr targets
    // follows the same pattern as `rupu run`; the tmpdir lives for the
    // entire workflow execution.
    let _clone_guard: Option<tempfile::TempDir>;
    let workspace_path: std::path::PathBuf;
    let system_prompt_suffix: Option<String>;
    // Issue context — populated when run-target resolves to an issue.
    // The orchestrator's StepContext binds this as `{{issue.*}}` in
    // step prompts + `when:` expressions; RunRecord persists the
    // textual ref so `rupu workflow runs --issue <ref>` can filter.
    let mut issue_payload: Option<serde_json::Value> = None;
    let mut issue_ref_text: Option<String> = None;
    match target {
        None => {
            _clone_guard = None;
            workspace_path = pwd.clone();
            system_prompt_suffix = None;
        }
        Some(s) => match crate::run_target::parse_run_target(s) {
            Err(_) => {
                // Not a valid target — ignore silently (workflow inputs
                // don't have a free-form prompt field to absorb it).
                _clone_guard = None;
                workspace_path = pwd.clone();
                system_prompt_suffix = None;
            }
            Ok(run_target) => {
                let suffix = Some(crate::run_target::format_run_target_for_prompt(&run_target));
                let (guard, path) = match &run_target {
                    crate::run_target::RunTarget::Repo {
                        platform,
                        owner,
                        repo,
                        ..
                    }
                    | crate::run_target::RunTarget::Pr {
                        platform,
                        owner,
                        repo,
                        ..
                    } => {
                        let r = rupu_scm::RepoRef {
                            platform: *platform,
                            owner: owner.clone(),
                            repo: repo.clone(),
                        };
                        let tmp = tempfile::tempdir()?;
                        // The owner is already in scope (`r` is a full
                        // `RepoRef`) — run the owner/path rule engine
                        // via `repo_for` instead of the old
                        // `mcp_registry.repo(platform)` shim's
                        // lexicographically-first pick, mirroring the
                        // sibling `RunTarget::Issue` arm's `issues_for`
                        // call below.
                        rupu_scm::clone_repo_ref(
                            &mcp_registry,
                            &r,
                            tmp.path(),
                            Some(pwd.as_path()),
                            None,
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                        let p = tmp.path().to_path_buf();
                        (Some(tmp), p)
                    }
                    crate::run_target::RunTarget::Issue {
                        tracker,
                        project,
                        number,
                    } => {
                        // Pre-fetch the issue once at run-start so step
                        // prompts can reference `{{issue.title}}` /
                        // `{{issue.body}}` / `{{issue.labels}}` etc.
                        // without each step having to call the
                        // IssueConnector.
                        let i = rupu_scm::IssueRef {
                            tracker: *tracker,
                            project: project.clone(),
                            number: *number,
                        };
                        // The owner is already in scope (`project` is
                        // `"owner/repo"` for GitHub/GitLab) — run the
                        // owner/path rule engine via `issues_for` instead
                        // of the old `mcp_registry.issues(tracker)`
                        // shim's lexicographically-first pick.
                        let issue_repo = match tracker {
                            rupu_scm::IssueTracker::Github => Some(rupu_scm::Platform::Github),
                            rupu_scm::IssueTracker::Gitlab => Some(rupu_scm::Platform::Gitlab),
                            rupu_scm::IssueTracker::Linear | rupu_scm::IssueTracker::Jira => None,
                        }
                        .zip(project.split_once('/'))
                        .map(|(platform, (owner, repo))| rupu_scm::RepoRef {
                            platform,
                            owner: owner.to_string(),
                            repo: repo.to_string(),
                        });
                        let (_account, conn) = mcp_registry.issues_for(
                            *tracker,
                            issue_repo.as_ref(),
                            Some(pwd.as_path()),
                            None,
                        )?;
                        match conn.get_issue(&i).await {
                            Ok(issue) => {
                                issue_payload = serde_json::to_value(&issue).ok();
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    "failed to fetch issue at run-start; {{issue.*}} will be empty"
                                );
                            }
                        }
                        issue_ref_text = Some(format!("{}:{}/issues/{}", tracker, project, number));
                        (None, pwd.clone())
                    }
                };
                _clone_guard = guard;
                workspace_path = path;
                system_prompt_suffix = suffix;
            }
        },
    }

    let invocation_source = if target.is_some() {
        RunTriggerSource::IssueCommand
    } else if run_id_override.is_some() && event.is_some() {
        RunTriggerSource::CronEvent
    } else if event.is_some() {
        RunTriggerSource::EventDispatch
    } else {
        RunTriggerSource::WorkflowCli
    };

    let outcome = execute_workflow_invocation(
        name,
        workflow,
        body,
        path,
        global,
        ExplicitWorkflowRunContext {
            project_root: project_root.clone(),
            workspace_path,
            customer_dir: Some(pwd.clone()),
            workspace_id: ws.id,
            inputs,
            mode: {
                warn_if_ask_mode_is_effectively_bypass(mode, mode.unwrap_or("ask"));
                mode.unwrap_or("ask").to_string()
            },
            invocation_source,
            event,
            issue: issue_payload,
            issue_ref: issue_ref_text,
            system_prompt_suffix,
            attach_ui,
            // Pass the id minted above so `execute_workflow_invocation`
            // uses the SAME run id the netflow sink / SCM registry just
            // built above were rooted at, rather than minting a second,
            // different one.
            run_id_override: Some(run_id.clone()),
            strict_templates: false,
            run_envelope_template: None,
            worker: None,
            live_event_hook: None,
            shared_printer: None,
            live_view,
            plain,
        },
        overlay,
        None,
    )
    .await;
    root_netflow.finish_leftover().await;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_path_with_outcome(
    workflow_path: PathBuf,
    project_root: Option<PathBuf>,
    workspace_path: PathBuf,
    inputs: Vec<(String, String)>,
    mode: Option<&str>,
    event: Option<serde_json::Value>,
    attach_ui: bool,
    run_id_override: Option<String>,
    view: Option<LiveViewMode>,
    webhook_origin: Option<rupu_webhook::VerifiedWebhookMatch>,
) -> anyhow::Result<RunOutcomeSummary> {
    let body = std::fs::read_to_string(&workflow_path)?;
    let workflow = Workflow::parse(&body)?;
    let workflow_name = workflow.name.clone();

    let global = paths::global_dir()?;
    paths::ensure_dir(&global)?;

    let ws_store = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    };
    let ws = rupu_workspace::upsert(&ws_store, &workspace_path)?;
    if let Err(err) = crate::cmd::repos::auto_track_checkout(&global, &workspace_path) {
        warn!(
            path = %workspace_path.display(),
            error = %err,
            "failed to auto-track checkout"
        );
    }

    let invocation_source = if event.is_some() {
        RunTriggerSource::EventDispatch
    } else {
        RunTriggerSource::WorkflowCli
    };

    execute_workflow_invocation(
        &workflow_name,
        workflow,
        body,
        workflow_path,
        global,
        ExplicitWorkflowRunContext {
            project_root,
            workspace_path,
            customer_dir: None,
            workspace_id: ws.id,
            inputs,
            mode: {
                warn_if_ask_mode_is_effectively_bypass(mode, mode.unwrap_or("ask"));
                mode.unwrap_or("ask").to_string()
            },
            invocation_source,
            event,
            issue: None,
            issue_ref: None,
            system_prompt_suffix: None,
            attach_ui,
            run_id_override,
            strict_templates: false,
            run_envelope_template: None,
            worker: None,
            live_event_hook: None,
            shared_printer: None,
            live_view: view.unwrap_or(LiveViewMode::Focused),
            plain: false,
        },
        FleetRunOverlay::default(),
        webhook_origin,
    )
    .await
}

pub async fn run_with_explicit_context(
    name: &str,
    ctx: ExplicitWorkflowRunContext,
) -> anyhow::Result<RunOutcomeSummary> {
    let global = paths::global_dir()?;
    paths::ensure_dir(&global)?;
    let path = locate_workflow_in(&global, ctx.project_root.as_deref(), name)?;
    let body = std::fs::read_to_string(&path)?;
    let workflow = Workflow::parse(&body)?;
    execute_workflow_invocation(
        name,
        workflow,
        body,
        path,
        global,
        ctx,
        FleetRunOverlay::default(),
        None,
    )
    .await
}

fn build_run_envelope(
    run_id: String,
    workflow: &Workflow,
    workflow_body: &str,
    workflow_path: &Path,
    ctx: &ExplicitWorkflowRunContext,
    worker: &ExecutionWorkerContext,
) -> RunEnvelope {
    let template = ctx.run_envelope_template.clone().unwrap_or_default();
    let repo_ref = template.repo_ref.clone().or_else(|| {
        ctx.project_root
            .as_deref()
            .or(Some(ctx.workspace_path.as_path()))
            .and_then(|path| crate::cmd::issues::autodetect_repo_from_path(path).ok())
            .map(|repo| crate::cmd::issues::canonical_repo_ref(&repo))
    });
    let issue_ref = ctx.issue_ref.clone();
    let target = template.target.clone().or_else(|| issue_ref.clone());

    RunEnvelope {
        version: RunEnvelope::VERSION,
        run_id,
        kind: RunKind::WorkflowRun,
        workflow: WorkflowBinding {
            name: workflow.name.clone(),
            source_path: workflow_path.to_path_buf(),
            fingerprint: workflow_fingerprint(workflow_body),
        },
        repo: Some(RepoBinding {
            repo_ref,
            project_root: ctx.project_root.clone(),
            workspace_id: ctx.workspace_id.clone(),
            workspace_path: ctx.workspace_path.clone(),
        }),
        trigger: RunTrigger {
            source: ctx.invocation_source.clone(),
            wake_id: template.wake_id,
            event_id: template.event_id,
        },
        inputs: ctx.inputs.iter().cloned().collect(),
        context: Some(RunContext {
            issue_ref,
            target,
            event_present: ctx.event.is_some(),
            issue_present: ctx.issue.is_some(),
        }),
        execution: ExecutionRequest {
            backend: Some(
                template
                    .backend
                    .unwrap_or_else(|| "local_worktree".to_string()),
            ),
            permission_mode: ctx.mode.clone(),
            workspace_strategy: template.workspace_strategy,
            strict_templates: ctx.strict_templates,
            attach_ui: ctx.attach_ui,
        },
        autoflow: template.autoflow_name.map(|name| AutoflowEnvelope {
            name,
            claim_id: template.autoflow_claim_id,
            priority: template.autoflow_priority.unwrap_or_default(),
        }),
        correlation: template.correlation,
        worker: Some(WorkerRequest {
            requested_worker: template.requested_worker,
            assigned_worker_id: Some(worker.worker_id.clone()),
        }),
    }
}

fn workflow_fingerprint(body: &str) -> String {
    let digest = Sha256::digest(body.as_bytes());
    format!("sha256:{}", hex::encode(digest))
}

pub(crate) fn local_host_name() -> String {
    whoami::fallible::hostname().unwrap_or_else(|_| "unknown-host".to_string())
}

pub(crate) fn sanitize_worker_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn default_execution_worker_context(
    kind: WorkerKind,
    name_override: Option<&str>,
) -> ExecutionWorkerContext {
    let host = local_host_name();
    let display_name = name_override
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{}@{}", whoami::username(), host));
    let suffix = match kind {
        WorkerKind::Cli => "cli",
        WorkerKind::AutoflowServe => "serve",
    };
    let worker_id = format!(
        "worker_local_{}_{}",
        sanitize_worker_component(&display_name),
        suffix
    );
    ExecutionWorkerContext {
        worker_id,
        kind,
        name: display_name,
    }
}

fn repo_host_from_ref(repo_ref: Option<&str>) -> Option<String> {
    repo_ref
        .and_then(|value| value.split(':').next())
        .map(ToOwned::to_owned)
}

pub(crate) fn upsert_worker_record(
    global: &Path,
    worker: &ExecutionWorkerContext,
    backend_id: &str,
    permission_mode: &str,
    repo_ref: Option<&str>,
) -> anyhow::Result<WorkerRecord> {
    let store = WorkerStore {
        root: paths::autoflow_workers_dir(global),
    };
    let now = chrono::Utc::now().to_rfc3339();
    let existing = store
        .load(&worker.worker_id)
        .map_err(|e| anyhow::anyhow!("load worker record: {e}"))?;
    let registered_at = existing
        .as_ref()
        .map(|record| record.registered_at.clone())
        .unwrap_or_else(|| now.clone());
    let mut capabilities = existing
        .map(|record| record.capabilities)
        .unwrap_or_default();
    if !capabilities
        .backends
        .iter()
        .any(|value| value == backend_id)
    {
        capabilities.backends.push(backend_id.to_string());
        capabilities.backends.sort();
    }
    if !capabilities
        .permission_modes
        .iter()
        .any(|value| value == permission_mode)
    {
        capabilities
            .permission_modes
            .push(permission_mode.to_string());
        capabilities.permission_modes.sort();
    }
    if let Some(host) = repo_host_from_ref(repo_ref) {
        if !capabilities.scm_hosts.iter().any(|value| value == &host) {
            capabilities.scm_hosts.push(host);
            capabilities.scm_hosts.sort();
        }
    }
    let record = WorkerRecord {
        version: WorkerRecord::VERSION,
        worker_id: worker.worker_id.clone(),
        kind: worker.kind,
        name: worker.name.clone(),
        host: local_host_name(),
        capabilities,
        registered_at,
        last_seen_at: now,
    };
    store
        .save(&record)
        .map_err(|e| anyhow::anyhow!("save worker record: {e}"))?;
    Ok(record)
}

fn prepare_local_run(envelope: &RunEnvelope, worker_id: &str) -> anyhow::Result<PreparedRun> {
    let backend = LocalWorktreeBackend;
    if !backend.can_execute(envelope) {
        let backend_id = envelope
            .execution
            .backend
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        return Err(anyhow::anyhow!(
            "unsupported execution backend `{backend_id}` for local workflow invocation"
        ));
    }
    let repo = envelope.repo.as_ref().ok_or_else(|| {
        anyhow::anyhow!("run envelope is missing repo binding for local workflow invocation")
    })?;
    Ok(PreparedRun {
        version: PreparedRun::VERSION,
        run_id: envelope.run_id.clone(),
        backend_id: envelope
            .execution
            .backend
            .clone()
            .unwrap_or_else(|| backend.id().to_string()),
        workspace_path: repo.workspace_path.clone(),
        project_root: repo.project_root.clone(),
        repo_ref: repo.repo_ref.clone(),
        issue_ref: envelope
            .context
            .as_ref()
            .and_then(|ctx| ctx.issue_ref.clone()),
        workspace_strategy: envelope.execution.workspace_strategy.clone(),
        worker_id: Some(worker_id.to_string()),
    })
}

fn build_artifact_manifest(
    run_store: &rupu_orchestrator::RunStore,
    run: &rupu_orchestrator::RunRecord,
    prepared: &PreparedRun,
) -> anyhow::Result<ArtifactManifest> {
    let mut manifest = ArtifactManifest::new(run.id.clone(), prepared.backend_id.clone());
    manifest.worker_id = prepared.worker_id.clone();
    manifest.artifacts.push(ArtifactRef {
        id: "art_run_record".into(),
        kind: ArtifactKind::RunRecord,
        name: "run-record".into(),
        producer: "run".into(),
        local_path: Some(run_store.run_json_path(&run.id)),
        uri: None,
        inline_json: None,
    });
    manifest.artifacts.push(ArtifactRef {
        id: "art_run_envelope".into(),
        kind: ArtifactKind::RunEnvelope,
        name: "run-envelope".into(),
        producer: "run".into(),
        local_path: Some(run_store.run_envelope_path(&run.id)),
        uri: None,
        inline_json: None,
    });
    manifest.artifacts.push(ArtifactRef {
        id: "art_workflow_snapshot".into(),
        kind: ArtifactKind::WorkflowSnapshot,
        name: "workflow-snapshot".into(),
        producer: "run".into(),
        local_path: Some(run_store.workflow_snapshot_path(&run.id)),
        uri: None,
        inline_json: None,
    });
    // Best-effort: the manifest is written after a run that may have ended
    // because its step results could not be read back (the inline
    // approve-resume's read). The run-level artifacts and the metadata the
    // manifest path rides along with (`source_wake_id` labels the run's
    // trigger) still land; the step transcripts that could not be
    // enumerated are what is missing — logged, and named in the run
    // summary's `step_results_error`, so a reader of the manifest can tell
    // them from a run that had no steps.
    let (steps, step_results_error) = match run_store.read_step_results(&run.id) {
        Ok(steps) => (steps, None),
        Err(e) => {
            tracing::warn!(run_id = %run.id, error = %e, "artifact manifest: step results unreadable; the manifest lists no step transcripts");
            (Vec::new(), Some(e.to_string()))
        }
    };
    for step in steps {
        manifest.artifacts.push(ArtifactRef {
            id: format!(
                "art_step_{}_transcript",
                sanitize_worker_component(&step.step_id)
            ),
            kind: ArtifactKind::StepTranscript,
            name: format!("{} transcript", step.step_id),
            producer: format!("step.{}", step.step_id),
            local_path: Some(step.transcript_path.clone()),
            uri: None,
            inline_json: None,
        });
    }
    manifest.artifacts.push(ArtifactRef {
        id: "art_run_summary".into(),
        kind: ArtifactKind::Summary,
        name: "run-summary".into(),
        producer: "run".into(),
        local_path: None,
        uri: None,
        inline_json: Some({
            let mut summary = serde_json::json!({
                "status": run.status.as_str(),
                "awaiting_step_id": run.awaiting_step_id,
                "error_message": run.error_message,
                "issue_ref": run.issue_ref,
                "workspace_id": run.workspace_id,
            });
            if let Some(error) = step_results_error {
                summary["step_results_error"] = serde_json::Value::String(error);
            }
            summary
        }),
    });
    Ok(manifest)
}

fn run_result_status(status: rupu_orchestrator::RunStatus) -> RunResultStatus {
    match status {
        rupu_orchestrator::RunStatus::AwaitingApproval => RunResultStatus::AwaitingApproval,
        rupu_orchestrator::RunStatus::Failed
        | rupu_orchestrator::RunStatus::Rejected
        | rupu_orchestrator::RunStatus::Cancelled => RunResultStatus::Failed,
        rupu_orchestrator::RunStatus::Pending
        | rupu_orchestrator::RunStatus::Running
        | rupu_orchestrator::RunStatus::Paused
        | rupu_orchestrator::RunStatus::Completed => RunResultStatus::Completed,
    }
}

async fn persist_portable_run_metadata(
    run_store: &rupu_orchestrator::RunStore,
    prepared: &PreparedRun,
    source_wake_id: Option<&str>,
) -> anyhow::Result<Option<(PathBuf, RunResult)>> {
    let Ok(run) = run_store.load(&prepared.run_id) else {
        return Ok(None);
    };
    let manifest = build_artifact_manifest(run_store, &run, prepared)?;
    let manifest_path = run_store.write_artifact_manifest(&prepared.run_id, &manifest)?;
    // Under the run lock, on the blocking pool, onto the record as it is
    // now whatever its status: these four fields belong to no status
    // transition (`source_wake_id` is what labels the run's trigger in
    // `rupu workflow runs` and the CP), so a run cancelled or failed
    // meanwhile gets them too and keeps its cancel — only these fields are
    // touched. The result then reports the status the disk holds.
    let run = {
        let (id, backend_id, worker_id, wake, path) = (
            prepared.run_id.clone(),
            prepared.backend_id.clone(),
            prepared.worker_id.clone(),
            source_wake_id.map(ToOwned::to_owned),
            manifest_path.clone(),
        );
        run_store
            .blocking(move |s| {
                s.modify_fields(&id, |run| {
                    run.backend_id = Some(backend_id);
                    run.worker_id = worker_id;
                    run.source_wake_id = wake;
                    run.artifact_manifest_path = Some(path);
                    true
                })
            })
            .await?
    };

    let result = RunResult {
        version: RunResult::VERSION,
        run_id: run.id.clone(),
        backend_id: prepared.backend_id.clone(),
        status: run_result_status(run.status),
        worker_id: prepared.worker_id.clone(),
        source_wake_id: source_wake_id.map(ToOwned::to_owned),
        artifact_manifest: Some(manifest),
    };
    Ok(Some((manifest_path, result)))
}

/// What an agentiflow-launched workflow unit adds to an otherwise ordinary run
/// (`rupu workflow run --engagement-profile … --fleet-run-dir …`). The default
/// is the empty overlay — no engagement, the workflow's own scope — which is
/// what every run that does not pass those flags (and every autoflow run)
/// gets, so it behaves exactly as it did before the overlay existed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FleetRunOverlay {
    /// Engagement profile id(s) every step's findings are validated against.
    /// Empty = the native `code` path (no engagement).
    pub engagement_profiles: Vec<String>,
    /// Coverage/findings scope to report every step under instead of the
    /// workflow's name: the agentiflow run dir's name. `None` = the
    /// workflow's own name.
    pub scope_name: Option<String>,
    /// Set when another run launched this one (`--launch-*`): every step
    /// carries its depth, ceiling, caps and usage root.
    pub link: Option<rupu_runtime::argv::LaunchLink>,
    /// The codename the launching run minted (`--codename`).
    pub codename: Option<rupu_codename::Codename>,
    /// The catalog id the launching run looked `--file` up under
    /// (`--workflow-name`): the run's name.
    pub workflow_name: Option<String>,
}

impl FleetRunOverlay {
    /// Build the overlay from `rupu workflow run`'s flags. The scope is the
    /// agentiflow run dir's final path component — the same derivation as
    /// `rupu run`'s `--fleet-run-dir`, so a unit's findings land in the very
    /// scope the lead's own do.
    pub(crate) fn from_flags(
        engagement_profiles: Vec<String>,
        fleet_run_dir: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let scope_name = fleet_run_dir
            .map(|dir| {
                dir.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "--fleet-run-dir `{}` has no directory name to use as the agentiflow scope",
                            dir.display()
                        )
                    })
            })
            .transpose()?;
        Ok(Self {
            engagement_profiles,
            scope_name,
            link: None,
            codename: None,
            workflow_name: None,
        })
    }
}

/// Whether `execute_workflow_invocation` prints the shared completion summary.
///
/// Only a direct, interactive run: `attach_ui` excludes cron / webhook /
/// `run_by_*` (no-UI) runs, and a shared printer means an autoflow cycle is
/// interleaving many runs' lines through one printer, where a multi-line block
/// per run would tear the stream. Pure so the "who prints" decision is
/// unit-testable without running a workflow.
fn summary_enabled(attach_ui: bool, has_shared_printer: bool) -> bool {
    attach_ui && !has_shared_printer
}

#[allow(clippy::too_many_arguments)]
async fn execute_workflow_invocation(
    name: &str,
    workflow: Workflow,
    body: String,
    workflow_path: PathBuf,
    global: PathBuf,
    ctx: ExplicitWorkflowRunContext,
    overlay: FleetRunOverlay,
    webhook_match: Option<rupu_webhook::VerifiedWebhookMatch>,
) -> anyhow::Result<RunOutcomeSummary> {
    // Resolved first, before any run state is created: a bad engagement id
    // fails the invocation loudly instead of leaving a half-started run
    // record behind. An empty selection is `None` (the native code path).
    let engagement = crate::findings_opts::resolve_engagement(
        &global,
        &ctx.workspace_path,
        &overlay.engagement_profiles,
    )?;
    // Borrow alias used by the input-snippet renderer at the
    // `run_workflow` call sites below. `body` is consumed by `opts`
    // (cloned) so we keep the `Path` and `&str` references local.
    let path = workflow_path;
    let run_id = ctx
        .run_id_override
        .clone()
        .unwrap_or_else(|| format!("run_{}", Ulid::new()));
    // Bind before any execution; provenance never comes from ctx.event or a
    // caller-supplied envelope. Changed matching rules fail this dispatch.
    let webhook_origin = webhook_match
        .as_ref()
        .map(|origin| origin.bind(&run_id, &ctx.workspace_id, &body))
        .transpose()?;
    let worker_ctx = ctx
        .worker
        .clone()
        .unwrap_or_else(|| default_execution_worker_context(WorkerKind::Cli, None));
    let run_envelope =
        build_run_envelope(run_id.clone(), &workflow, &body, &path, &ctx, &worker_ctx);
    let backend_id = run_envelope
        .execution
        .backend
        .clone()
        .unwrap_or_else(|| "local_worktree".to_string());
    let worker_record = upsert_worker_record(
        &global,
        &worker_ctx,
        &backend_id,
        &ctx.mode,
        run_envelope
            .repo
            .as_ref()
            .and_then(|repo| repo.repo_ref.as_deref()),
    )?;
    let prepared_run = prepare_local_run(&run_envelope, &worker_record.worker_id)?;
    // The directory this run's customer is looked up from. Persisted next to
    // the run (below) so `workflow resume` finds the same customer even when
    // `workspace_path` is an autoflow worktree or a temp clone.
    let customer_lookup_dir = ctx
        .customer_dir
        .clone()
        .unwrap_or_else(|| ctx.workspace_path.clone());
    let cfg_paths =
        paths::config_paths(&global, ctx.project_root.as_deref(), &customer_lookup_dir)?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    let resolver = Arc::new(crate::accounts::resolver_for(&cfg));

    let transcripts = paths::transcripts_dir(&global, ctx.project_root.as_deref());
    paths::ensure_dir(&transcripts)?;
    let transcripts_dir_snapshot = transcripts.clone();

    // Netflow capture for this run. `run_id` is already resolved above
    // (either `ctx.run_id_override` or a freshly minted one); this run's
    // linear steps will independently resolve the SAME
    // `<transcripts>/<run_id>.jsonl` via `DefaultStepFactory`, so this
    // registry's sink and every step's own sink converge on one ledger.
    // It is finished before the record turns terminal (`RootNetflow`,
    // armed once the run store exists below).
    let netflow = crate::netflow_sink::for_run(
        &global,
        ctx.project_root.as_deref(),
        &run_id,
        &transcripts.join(format!("{run_id}.jsonl")),
        crate::netflow_sink::root_stream(&global, overlay.link.as_ref(), &run_id),
    );
    let netflow_sink = netflow.sink.clone();
    let mcp_registry =
        Arc::new(rupu_scm::Registry::discover(resolver.as_ref(), &cfg, netflow_sink).await);

    let registry_for_notify = Arc::clone(&mcp_registry);
    let notify_issue_enabled = workflow.notify_issue;
    let workflow_name_for_notify = workflow.name.clone();
    let issue_ref_text_for_notify = ctx.issue_ref.clone();
    let issue_payload_for_notify = ctx.issue.clone();
    // Path context for the notify hook's account resolution. Deliberately
    // the run's PROJECT ROOT rather than `std::env::current_dir()`: this
    // notify fires wherever the run executes, which for a cron tick or a
    // `cp serve` resume worker is a daemon whose process cwd says nothing
    // about the repo. `project_root` is the path that actually identifies
    // this run, so it is the one a `[[scm.rules]]` `path = ...` rule
    // should be matched against. Without it, a config that routes by path
    // and not by owner resolves no account and the summary comment is
    // silently dropped.
    let notify_cwd_for_notify = ctx.project_root.clone();

    // Run-store first so the dispatcher can be constructed alongside the
    // factory and threaded onto every step's `ToolContext`.
    let inputs_map: BTreeMap<String, String> = ctx.inputs.into_iter().collect();
    let runs_dir = global.join("runs");
    paths::ensure_dir(&runs_dir)?;
    let run_store = Arc::new(rupu_orchestrator::RunStore::new(runs_dir.clone()));
    let root_netflow = RootNetflow::arm(Arc::clone(&run_store), &run_id, netflow);
    run_store
        .write_run_envelope(&run_id, &run_envelope)
        .map_err(|e| anyhow::anyhow!("persist run envelope: {e}"))?;
    if let Some(origin) = webhook_origin {
        origin
            .persist_new(&runs_dir.join(&run_id), &body)
            .map_err(|e| anyhow::anyhow!("persist webhook origin before launch: {e}"))?;
    }
    run_store
        .write_customer_dir(&run_id, &customer_lookup_dir)
        .map_err(|e| anyhow::anyhow!("persist customer lookup dir: {e}"))?;

    // Hoisted above the dispatcher build (was created a few lines further
    // down, right before `opts`) so the sub-agent dispatcher can be handed a
    // clone of the same sink and emit `DispatchStarted` / `DispatchCompleted`
    // into the same `events.jsonl` this run's opts carry.
    let event_sink_for_run = {
        let events_path = runs_dir.join(&run_id).join("events.jsonl");
        match rupu_orchestrator::executor::JsonlSink::create(&events_path) {
            Ok(sink) => Some(Arc::new(sink) as Arc<dyn rupu_orchestrator::executor::EventSink>),
            Err(e) => {
                tracing::warn!(error = %e, "failed to create events.jsonl; continuing without event sink");
                None
            }
        }
    };

    // The write options every finding-recording surface of this run shares:
    // the dispatcher's sub-agents, the action steps' tool context, and
    // each agent step (its profile resolved per step). The engagement is
    // `None` — the native code path — unless `--engagement-profile` selected
    // one, so a run without the flag builds exactly what it always did.
    let findings_base = rupu_coverage::FindingWriteOptions {
        engagement,
        ..crate::findings_opts::base_options(&global, &cfg.findings)
    };
    // Process-wide subprocess-capture backend, warmed off the async runtime
    // (its first call blocks).
    let net_capture = crate::netflow_sink::net_capture(&cfg.netflow).await;
    // Shared across this run's initial `opts` AND the inline
    // approve-resume `resume_opts` built further down this function —
    // same registry + mode the step factory carries, so agent steps and
    // action steps see identical permissions across a pause/resume
    // boundary too.
    let permission_mode = rupu_tools::PermissionMode::parse(&ctx.mode)?;
    // Every agent this run starts — its steps and their sub-agents — is
    // assembled over this run's config, registry, engagement and capture
    // (W3); one construction with `workflow resume` (R12). The namer is
    // shared by the orchestrator, the dispatcher and the inline
    // approve-resume below.
    let runtime =
        rupu_orchestrator::WorkflowRuntime::new(rupu_orchestrator::WorkflowRuntimeInputs {
            context: rupu_runtime::assembly::AssemblyContext {
                global: global.clone(),
                project_root: ctx.project_root.clone(),
                config: cfg.clone(),
                // The customer the config above was layered with — recorded
                // on the run so a resume uses it, not whatever the project
                // maps to later.
                customer: cfg_paths.customer_slug.clone(),
                resolver,
                scm: Some(Arc::clone(&mcp_registry)),
                findings: findings_base.clone(),
                net_capture: Some(net_capture),
                catalog: Some(Arc::new(rupu_orchestrator::FsCatalog::for_project_root(
                    &global,
                    ctx.project_root.as_deref(),
                ))),
            },
            workflow: workflow.clone(),
            run_id: run_id.clone(),
            workspace: rupu_runtime::assembly::WorkspaceBinding {
                id: ctx.workspace_id.clone(),
                path: ctx.workspace_path.clone(),
            },
            store: Arc::clone(&run_store),
            events: event_sink_for_run.clone(),
            mode: permission_mode,
            system_prompt_suffix: ctx.system_prompt_suffix.clone(),
            scope_name_override: overlay.scope_name.clone(),
            launcher: Some(Arc::new(rupu_launch::Launchers::local(&global, &cfg)?)),
            link: overlay.link.clone(),
            codename: overlay.codename.clone(),
        })?;
    // A launched workflow keeps its link across a resume.
    if let Some(link) = &overlay.link {
        run_store.write_launch_link(&run_id, link)?;
    }
    let naming = runtime.naming;
    let runtime_action_services = runtime.action_services;
    let factory = runtime.factory;

    let workflow_for_resume = workflow.clone();
    let workspace_path_for_resume = ctx.workspace_path.clone();
    let transcripts_for_resume = transcripts.clone();
    let event_for_resume = ctx.event.clone();
    let issue_for_resume = ctx.issue.clone();
    let issue_ref_for_resume = ctx.issue_ref.clone();
    let workspace_id_for_resume = ctx.workspace_id.clone();
    let factory_for_resume = Arc::clone(&factory);
    let run_store_for_resume = Arc::clone(&run_store);
    let body_for_resume = body.clone();
    let inputs_for_resume = inputs_map.clone();
    let mode_for_resume = permission_mode;
    let strict_templates = ctx.strict_templates;

    let unit_dispatcher = build_dispatcher_if_needed(
        &workflow,
        &global,
        ctx.project_root.as_deref(),
        Arc::clone(&run_store),
        cfg.pricing.clone(),
    );

    // Cooperative pause delivery for this (possibly detached) run process.
    // `cp serve` launches runs as detached `rupu workflow run <id>`
    // subprocesses that can't receive an in-memory pause signal, so we build
    // a token, hand it to `run_workflow`, and spawn a poller that trips it
    // when `cp serve`'s `pause_run` writes the pause marker. Backward
    // compatible: if no marker is ever written the token never trips and the
    // run behaves exactly as before.
    let pause_token = tokio_util::sync::CancellationToken::new();
    let pause_poller = spawn_pause_marker_poller(
        Arc::clone(&run_store_for_resume),
        run_id.clone(),
        pause_token.clone(),
    );

    let opts = OrchestratorRunOpts {
        run_step: run_step_policy_for(permission_mode, &cfg, ctx.workspace_path.clone()),
        workflow,
        inputs: inputs_map,
        workspace_id: ctx.workspace_id,
        workspace_path: ctx.workspace_path,
        transcript_dir: transcripts,
        factory,
        event: ctx.event,
        issue: ctx.issue,
        issue_ref: ctx.issue_ref,
        run_store: Some(run_store),
        workflow_yaml: Some(body.clone()),
        resume_from: None,
        run_id_override: Some(run_id.clone()),
        strict_templates,
        event_sink: event_sink_for_run,
        unit_dispatcher,
        action_services: Some(runtime_action_services.clone()),
        pause: Some(pause_token.clone()),
        naming: Some(Arc::clone(&naming)),
    };

    // The live view (dashboard + collapsed graph + firehose feed, drill
    // navigation) on a tty; `--plain` / `RUPU_LIVE_VIEW=0` / non-tty use the
    // line-printer path (with its approval loop). A run that parks at an
    // approval gate keeps the live view up: `a` / `r` decide the gate in-view
    // (`run_workflow_with_live_view` waits for the operator).
    let use_live_view = ctx.attach_ui
        && ctx.shared_printer.is_none()
        && live_view_enabled(io::stdout().is_terminal(), ctx.plain);

    // The shared completion summary (printed once after the run's UI has
    // finished — see the block after `workflow_result`) is for a direct,
    // interactive `run` only: `attach_ui` excludes cron / webhook / `run_by_*`
    // (no-UI) runs, and a `shared_printer` means an autoflow cycle is
    // interleaving many runs' lines through one printer, where a multi-line
    // block per run would tear the stream. Those surfaces keep the printer's
    // own terse completion line.
    let print_summary = summary_enabled(ctx.attach_ui, ctx.shared_printer.is_some());

    // The run's outcome, `Err` included: a runner `Err` (agent / render /
    // action failure, or a cancel that landed on disk while the run was
    // finishing) still leaves a terminal run on disk, so the shared summary
    // and the issue notification below see it before it propagates.
    let run_outcome: anyhow::Result<OrchestratorRunResult> = if use_live_view {
        run_workflow_with_live_view(
            opts,
            workflow_for_resume.clone(),
            runs_dir.clone(),
            run_id.clone(),
            cfg.pricing.clone(),
        )
        .await
        .map_err(|e| to_anyhow_with_input_snippet(e, &path, &body))
    } else if ctx.attach_ui {
        let runner_task = spawn_runner(opts, run_id.clone());
        let rid = run_id.clone();

        let mut attach_opts = crate::output::workflow_printer::AttachOpts {
            skip_header: false,
            skip_count: 0,
            live_event_hook: ctx.live_event_hook.clone(),
            view_mode: ctx.live_view,
            suppress_done_line: print_summary,
            pricing: cfg.pricing.clone(),
            // This invocation owns the run: a gate decided elsewhere that
            // nothing applies is applied here (`AttachOutcome::TakeOver`).
            take_over_decisions: true,
        };
        let mut current_runner = runner_task;
        // Whether `current_runner` is a takeover's (`AttachOutcome::TakeOver`),
        // which may find the run already claimed by the decider's runner.
        let mut current_is_takeover = false;
        let mut current_run_id = rid.clone();
        let shared_printer = ctx.shared_printer.clone();

        loop {
            let name_owned = name.to_string();
            let rid_for_attach = current_run_id.clone();
            let runs_dir_for_attach = runs_dir.clone();
            let transcripts_for_attach = transcripts_dir_snapshot.clone();
            let attach_opts_for_attach = attach_opts.clone();
            let shared_printer_for_attach = shared_printer.clone();
            let outcome_result = tokio::task::spawn_blocking(move || {
                let printer_store = rupu_orchestrator::RunStore::new(runs_dir_for_attach.clone());
                let interactive_retained = shared_printer_for_attach.is_none()
                    && io::stdin().is_terminal()
                    && io::stdout().is_terminal()
                    && attach_opts_for_attach.skip_count == 0;
                if interactive_retained {
                    crate::output::workflow_printer::attach_and_render_interactive_with(
                        &name_owned,
                        &rid_for_attach,
                        &runs_dir_for_attach,
                        &printer_store,
                        attach_opts_for_attach,
                    )
                } else if let Some(shared_printer) = shared_printer_for_attach {
                    let mut printer = shared_printer
                        .lock()
                        .map_err(|_| io::Error::other("shared printer poisoned"))?;
                    crate::output::workflow_printer::attach_and_print_with(
                        &name_owned,
                        &rid_for_attach,
                        &runs_dir_for_attach,
                        &transcripts_for_attach,
                        &mut printer,
                        &printer_store,
                        attach_opts_for_attach,
                    )
                } else {
                    let mut printer = crate::output::LineStreamPrinter::new();
                    crate::output::workflow_printer::attach_and_print_with(
                        &name_owned,
                        &rid_for_attach,
                        &runs_dir_for_attach,
                        &transcripts_for_attach,
                        &mut printer,
                        &printer_store,
                        attach_opts_for_attach,
                    )
                }
            })
            .await;
            let outcome = printer_outcome(outcome_result);

            use crate::output::workflow_printer::AttachOutcome;
            if matches!(outcome, AttachOutcome::Cancelled) {
                current_runner.abort();
                let _ = current_runner.await;
                let summary = finish_operator_cancel(
                    run_store_for_resume.as_ref(),
                    &prepared_run,
                    run_envelope.trigger.wake_id.as_deref(),
                    &current_run_id,
                )
                .await?;
                // The retained view is already torn down; this early return
                // skips the shared summary print below, so print it here.
                if print_summary {
                    print_completion_summary(&runs_dir, &current_run_id, &cfg.pricing);
                }
                return Ok(summary);
            }

            let result = match current_runner.await {
                Ok(Ok(result)) => result,
                // A takeover whose claim lost to the decider's own runner —
                // it ran (or is running) the run in its process. The printer
                // followed the run there; its record is the outcome.
                Ok(Err(e)) if current_is_takeover && lost_the_run_to_another_runner(&e) => {
                    OrchestratorRunResult {
                        step_results: Vec::new(),
                        run_id: current_run_id.clone(),
                        awaiting: None,
                        // Handed off to a runner whose pid this process never
                        // learned: `outcome_from_record` reads the record.
                        handed_off_to: Some(0),
                    }
                }
                // The printer has finished; the shared summary below still
                // prints before the runner's error propagates (the printer's
                // own failure line above keeps the `error:` text).
                Ok(Err(e)) => break Err(to_anyhow_with_input_snippet(e, &path, &body)),
                // A panicked runner ends the invocation like any other
                // runner error: through the shared summary and the
                // portable-metadata persist below, as the live view's does.
                Err(e) => break Err(anyhow::anyhow!("workflow task panicked: {e}")),
            };

            match outcome {
                // The run may have ended in another process — a gate decided
                // elsewhere and applied by the decider's runner, a cancel —
                // after this process's runner parked or handed off: the
                // record, not that stale result, is the outcome.
                AttachOutcome::Done | AttachOutcome::Detached => {
                    break outcome_from_record(&run_store_for_resume, &current_run_id, result);
                }
                // A legacy reject finalized the run. A path-scoped run's
                // (spec §7) is a decision a runner applies — pruning only the
                // gate's own path — so it resumes inline below, like an
                // approval.
                AttachOutcome::Rejected
                    if run_store_for_resume
                        .load(&current_run_id)
                        .map_or(true, |r| r.gate_decisions.is_empty()) =>
                {
                    break Ok(result);
                }
                AttachOutcome::Cancelled => {
                    unreachable!("cancelled outcome is handled before join")
                }
                // An inline decision — or a decision recorded elsewhere that
                // nothing else is applying (`TakeOver`) — is applied by
                // resuming the run here. A takeover adds no decision of its
                // own (`awaited_step_id` empty: `ResumeState::from_decisions`),
                // so the recorded one is applied once; and the resume claims
                // the run (`RunStore::claim_runner`), so a decider's runner
                // that got there first keeps it and this one follows.
                outcome @ (AttachOutcome::Approved { .. }
                | AttachOutcome::Rejected
                | AttachOutcome::TakeOver { .. }) => {
                    let (awaited_step_id, seen_step_results) = match outcome {
                        AttachOutcome::Approved { awaited_step_id } => (awaited_step_id, None),
                        AttachOutcome::TakeOver { seen_step_results } => {
                            (String::new(), Some(seen_step_results))
                        }
                        _ => (String::new(), None),
                    };
                    current_is_takeover = seen_step_results.is_some();
                    // Unreadable step results end the invocation like a
                    // runner error — through the summary and the
                    // portable-metadata persist below, not an early return.
                    let prior_records = match run_store_for_resume
                        .read_step_results(&current_run_id)
                    {
                        Ok(records) => records,
                        Err(e) => break Err(anyhow::anyhow!("read step results for resume: {e}")),
                    };
                    let prior_count = prior_records.len();
                    let prior_step_results: Vec<rupu_orchestrator::StepResult> = prior_records
                        .iter()
                        .map(rupu_orchestrator::StepResult::from)
                        .collect();
                    let resume = rupu_orchestrator::ResumeState::from_approval(
                        current_run_id.clone(),
                        prior_step_results,
                        awaited_step_id,
                    );
                    let factory_dyn: Arc<dyn rupu_orchestrator::StepFactory> =
                        factory_for_resume.clone();
                    let resume_event_sink = {
                        let events_path = runs_dir.join(&current_run_id).join("events.jsonl");
                        match rupu_orchestrator::executor::JsonlSink::create(&events_path) {
                            Ok(sink) => {
                                Some(Arc::new(sink)
                                    as Arc<dyn rupu_orchestrator::executor::EventSink>)
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    "failed to open events.jsonl for inline resume; continuing without event sink"
                                );
                                None
                            }
                        }
                    };
                    let resume_unit_dispatcher = build_dispatcher_if_needed(
                        &workflow_for_resume,
                        &global,
                        ctx.project_root.as_deref(),
                        Arc::clone(&run_store_for_resume),
                        cfg.pricing.clone(),
                    );
                    let resume_opts = OrchestratorRunOpts {
                        run_step: run_step_policy_for(
                            mode_for_resume,
                            &cfg,
                            workspace_path_for_resume.clone(),
                        ),
                        workflow: workflow_for_resume.clone(),
                        inputs: inputs_for_resume.clone(),
                        workspace_id: workspace_id_for_resume.clone(),
                        workspace_path: workspace_path_for_resume.clone(),
                        transcript_dir: transcripts_for_resume.clone(),
                        factory: factory_dyn,
                        event: event_for_resume.clone(),
                        issue: issue_for_resume.clone(),
                        issue_ref: issue_ref_for_resume.clone(),
                        run_store: Some(Arc::clone(&run_store_for_resume)),
                        workflow_yaml: Some(body_for_resume.clone()),
                        resume_from: Some(resume),
                        run_id_override: None,
                        strict_templates,
                        event_sink: resume_event_sink,
                        unit_dispatcher: resume_unit_dispatcher,
                        action_services: Some(runtime_action_services.clone()),
                        pause: Some(pause_token.clone()),
                        // Same run, same namer: the resumed half keeps the
                        // static-slot words and dispatch counters.
                        naming: Some(Arc::clone(&naming)),
                    };
                    current_runner = spawn_runner(resume_opts, current_run_id.clone());
                    current_run_id = result.run_id.clone();
                    attach_opts = crate::output::workflow_printer::AttachOpts {
                        skip_header: true,
                        // A takeover's printer already showed what it saw.
                        skip_count: seen_step_results.unwrap_or(prior_count),
                        live_event_hook: ctx.live_event_hook.clone(),
                        view_mode: ctx.live_view,
                        suppress_done_line: print_summary,
                        pricing: cfg.pricing.clone(),
                        take_over_decisions: true,
                    };
                    let _ = result;
                }
            }
        }
    } else {
        // In the caller's task, which a panic must not take down: in `cp
        // serve` that is the cron loop, for good.
        match run_workflow_catching_panic(opts, &run_id).await {
            Ok(result) => result.map_err(|e| to_anyhow_with_input_snippet(e, &path, &body)),
            Err(panic) => Err(anyhow::anyhow!(
                "workflow runner panicked: {}",
                panic_message(&*panic)
            )),
        }
    };

    // The run has finished (terminal or paused); the marker poller has no
    // further use — stop it so it never outlives the run.
    pause_poller.abort();
    root_netflow.finish_leftover().await;

    // Shared completion summary: ONE truthful block for every interactive
    // path that reaches here — the alt-screen live view (its UI is torn down
    // by now and it no longer prints its own bare `completed · run_…` line)
    // and the retained / line-printer attach (which suppress their terse
    // success line via `AttachOpts::suppress_done_line`). Not printed for the
    // no-UI path or shared-printer callers (see `print_summary` above). Also
    // covers a run that parked at a gate (the formatter branches on
    // `AwaitingApproval` and prints the gate + approve/reject block) and a
    // run that failed or was cancelled, so the operator keeps the run id +
    // final state before the error propagates.
    if print_summary {
        print_completion_summary(&runs_dir, &run_id, &cfg.pricing);
    }

    if notify_issue_enabled {
        if let (Some(ref_text), Some(payload), Some(outcome)) = (
            &issue_ref_text_for_notify,
            &issue_payload_for_notify,
            run_summary_outcome(&run_outcome),
        ) {
            post_run_summary_to_issue(
                &registry_for_notify,
                ref_text,
                payload,
                &workflow_name_for_notify,
                &run_id,
                &outcome,
                notify_cwd_for_notify.as_deref(),
            )
            .await;
        }
    }

    finish_invocation(
        run_store_for_resume.as_ref(),
        &prepared_run,
        run_envelope.trigger.wake_id.as_deref(),
        run_outcome,
    )
    .await
}

/// The operator's `x` from the retained attach (`--plain` /
/// `RUPU_LIVE_VIEW=0`): the run is cancelled on disk ([`cancel_with_store`])
/// and, the run being over, its portable metadata (backend, worker, wake,
/// manifest path) is persisted like any other ending's — a cancelled run
/// carries it too — before the summary is returned, with the manifest path
/// it got. The metadata is persisted whatever the cancel returned: a run
/// that finished, or was cancelled by another process, between the
/// printer's last poll and the key is refused as already terminal, and is
/// over just the same — without its wake it would be labelled `manual`. The
/// cancel's own error is then what the caller gets; a metadata failure on
/// that path is logged, never masks it.
async fn finish_operator_cancel(
    run_store: &rupu_orchestrator::RunStore,
    prepared: &PreparedRun,
    source_wake_id: Option<&str>,
    run_id: &str,
) -> anyhow::Result<RunOutcomeSummary> {
    let cancelled = cancel_with_store(run_store, run_id, "cancelled by operator").await;
    let persisted = persist_portable_run_metadata(run_store, prepared, source_wake_id).await;
    if let Err(e) = cancelled {
        if let Err(pe) = persisted {
            tracing::warn!(run_id = %run_id, error = %pe, "portable run metadata not persisted after the refused cancel");
        }
        return Err(e);
    }
    let artifact_manifest_path = persisted?.map(|(path, _)| path);
    Ok(RunOutcomeSummary {
        run_id: run_id.to_string(),
        awaiting_step_id: None,
        artifact_manifest_path,
        backend_id: Some(prepared.backend_id.clone()),
        worker_id: prepared.worker_id.clone(),
    })
}

/// Whether a resume's runner refused because another runner has the run:
/// it finished it meanwhile (`RunAlreadyFinished`), or holds its execution
/// lease and is about to claim it (the lease is taken before
/// `RunStore::claim_runner` records the runner, so a resume arriving in
/// between sees `WouldBlock` rather than a live runner to hand off to).
fn lost_the_run_to_another_runner(e: &RunWfErr) -> bool {
    match e {
        RunWfErr::RunAlreadyFinished { .. } => true,
        RunWfErr::Io(io) => io.kind() == io::ErrorKind::WouldBlock,
        _ => false,
    }
}

/// The invocation's outcome for a run whose last stretch did not run in
/// this process's runner: it parked at a gate (and the gate was then
/// decided, or the run cancelled, in another process while the attach
/// followed it), or it handed the run off to another process's runner.
/// The record's status decides, as a run that went that way here would
/// have: completed — or rejected, as an inline reject ends — is `Ok`;
/// failed and cancelled are the errors (exit 1) a runner of this process
/// would have returned. A run still parked (the operator detached) or
/// still running elsewhere keeps the result it has.
fn outcome_from_record(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
    result: OrchestratorRunResult,
) -> anyhow::Result<OrchestratorRunResult> {
    use rupu_orchestrator::RunStatus;
    if result.awaiting.is_none() && result.handed_off_to.is_none() {
        return Ok(result);
    }
    let Ok(record) = store.load(run_id) else {
        return Ok(result);
    };
    let reason = record.error_message.clone().unwrap_or_default();
    match record.status {
        RunStatus::Completed | RunStatus::Rejected => {
            let step_results = store
                .read_step_results(run_id)
                .map(|records| {
                    records
                        .iter()
                        .map(rupu_orchestrator::StepResult::from)
                        .collect()
                })
                .unwrap_or(result.step_results);
            Ok(OrchestratorRunResult {
                step_results,
                run_id: result.run_id,
                awaiting: None,
                handed_off_to: result.handed_off_to,
            })
        }
        RunStatus::Failed => Err(anyhow::anyhow!("workflow run {run_id} failed: {reason}")),
        RunStatus::Cancelled => {
            Err(
                anyhow::Error::new(RunWorkflowError::RunCancelled { aborted: 0 })
                    .context(format!("workflow run {run_id} was cancelled: {reason}")),
            )
        }
        RunStatus::AwaitingApproval
        | RunStatus::Running
        | RunStatus::Pending
        | RunStatus::Paused => Ok(result),
    }
}

/// The attach loop's printer ending as the loop acts on it: its outcome,
/// or `Detached` when the printer failed or panicked — reported on stderr —
/// so the loop still waits for the runner, which goes on without a view,
/// and ends through the summary and the portable-metadata persist rather
/// than abandoning the run mid-way.
fn printer_outcome(
    joined: Result<
        io::Result<crate::output::workflow_printer::AttachOutcome>,
        tokio::task::JoinError,
    >,
) -> crate::output::workflow_printer::AttachOutcome {
    match joined {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(e)) => {
            eprintln!("rupu: printer error: {e}");
            crate::output::workflow_printer::AttachOutcome::Detached
        }
        Err(e) => {
            eprintln!("rupu: printer panicked: {e}");
            crate::output::workflow_printer::AttachOutcome::Detached
        }
    }
}

/// `execute_workflow_invocation`'s last step, run whatever the run
/// returned: the portable metadata (backend, worker, wake, manifest path)
/// is persisted first — a run cancelled or failed mid-way carries it too;
/// `source_wake_id` is what labels its trigger — and the run's own error,
/// if any, is what the caller gets: a metadata failure on that path is
/// logged, never masks it.
async fn finish_invocation(
    run_store: &rupu_orchestrator::RunStore,
    prepared: &PreparedRun,
    source_wake_id: Option<&str>,
    run_outcome: anyhow::Result<OrchestratorRunResult>,
) -> anyhow::Result<RunOutcomeSummary> {
    let persisted = persist_portable_run_metadata(run_store, prepared, source_wake_id).await;
    let workflow_result = match run_outcome {
        Ok(result) => result,
        Err(e) => {
            if let Err(pe) = persisted {
                tracing::warn!(run_id = %prepared.run_id, error = %pe, "portable run metadata not persisted after the run's error");
            }
            return Err(e);
        }
    };
    let artifact_manifest_path = persisted?.map(|(path, _)| path);

    Ok(RunOutcomeSummary {
        run_id: workflow_result.run_id,
        awaiting_step_id: workflow_result.awaiting.map(|a| a.step_id),
        artifact_manifest_path,
        backend_id: Some(prepared.backend_id.clone()),
        worker_id: prepared.worker_id.clone(),
    })
}

/// Whether `err` is the orchestrator reporting the run as cancelled —
/// `RunWorkflowError::RunCancelled`, the outcome of a whole-run cancel and
/// of a cancel that landed on disk while the run was finishing.
pub(crate) fn run_was_cancelled(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        matches!(
            e.downcast_ref::<RunWorkflowError>(),
            Some(RunWorkflowError::RunCancelled { .. })
        )
    })
}

/// The outcome clause of the issue summary comment, or `None` when the run
/// ended in an error that is not reported there (a hard failure).
fn run_summary_outcome(result: &anyhow::Result<OrchestratorRunResult>) -> Option<String> {
    match result {
        Ok(result) => Some(match &result.awaiting {
            Some(info) => format!("paused at step `{}` awaiting approval", info.step_id),
            // Every step in the result succeeded: the orchestrator returns
            // `Err` on a hard failure, so reaching here means a clean run.
            None => format!("completed ({} steps)", result.step_results.len()),
        }),
        Err(e) if run_was_cancelled(e) => Some("cancelled".to_string()),
        Err(_) => None,
    }
}

/// Post a one-line summary comment to the targeted issue describing
/// the run's `outcome` (see [`run_summary_outcome`]). Best-effort —
/// surfaces a `tracing::warn!` on failure rather than propagating, so a
/// slow / down issue tracker doesn't fail an otherwise-successful run.
async fn post_run_summary_to_issue(
    registry: &rupu_scm::Registry,
    ref_text: &str,
    payload: &serde_json::Value,
    workflow_name: &str,
    run_id: &str,
    outcome: &str,
    cwd: Option<&std::path::Path>,
) {
    // Reconstruct an `IssueRef` from the persisted text + payload.
    // The text carries the canonical
    // `<tracker>:<project>/issues/<N>` form; the JSON payload's
    // `r.tracker` field is more reliable for the typed value.
    let tracker_str = payload
        .pointer("/r/tracker")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // `tracker` and `platform` come from the same match arm so there is
    // one source of truth for "this tracker_str is repo-backed" — no
    // second match (and no `unreachable!`) needed below.
    let (tracker, platform) = match tracker_str {
        "github" => (rupu_scm::IssueTracker::Github, rupu_scm::Platform::Github),
        "gitlab" => (rupu_scm::IssueTracker::Gitlab, rupu_scm::Platform::Gitlab),
        other => {
            tracing::warn!(tracker = %other, "notifyIssue: unknown tracker; skipping comment");
            return;
        }
    };
    let project = payload
        .pointer("/r/project")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let number = payload
        .pointer("/r/number")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if project.is_empty() || number == 0 {
        tracing::warn!(ref_text, "notifyIssue: malformed payload; skipping comment");
        return;
    }
    // `project` is always `"owner/repo"` here — `tracker`/`platform`'s
    // match above already restricted this to GitHub/GitLab — so the
    // owner is in scope; run the owner/path rule engine via `issues_for`
    // instead of the old `registry.issues(tracker)` shim's
    // lexicographically-first pick. `cwd` is the run's project root (see
    // the caller), so path rules resolve here exactly as they do on the
    // run-start prefetch path; there is no `--account` on a post-run
    // notify to pass through.
    let issue_repo = project
        .split_once('/')
        .map(|(owner, repo)| rupu_scm::RepoRef {
            platform,
            owner: owner.to_string(),
            repo: repo.to_string(),
        });
    let r = rupu_scm::IssueRef {
        tracker,
        project,
        number,
    };

    let conn = match registry.issues_for(tracker, issue_repo.as_ref(), cwd, None) {
        Ok((_account, conn)) => conn,
        Err(e) => {
            tracing::warn!(
                tracker = %tracker,
                error = %e,
                "notifyIssue: no account resolved for tracker; skipping comment"
            );
            return;
        }
    };

    let body = format!(
        "🤖 rupu workflow `{}` (run `{}`) {}.\n\n\
         Inspect: `rupu workflow show-run {}`\n\
         Live: `rupu watch {}`",
        workflow_name, run_id, outcome, run_id, run_id,
    );

    if let Err(e) = conn.comment_issue(&r, &body).await {
        tracing::warn!(
            error = %e,
            ref_text,
            "notifyIssue: posting comment failed"
        );
    }
}

// DefaultStepFactory is now defined in rupu-orchestrator::step_factory.
// Construction sites below use rupu_orchestrator::DefaultStepFactory directly.

/// Warn when a workflow run will execute its agent steps at `bypass`
/// because no `--mode` was given (ISSUES.md I-78).
///
/// `ask` is the default mode, but a workflow step has no operator prompter,
/// so `ask` allows writes there (each step's transcript says so once with a
/// `permission_mode_degraded` notice) — a genuinely-prompting `ask` would
/// block on stdin and hang every scheduled run.
///
/// The operator decision (2026-07-28) was to keep that behavior rather than
/// tighten it: making `ask` deny writers would break every existing workflow
/// that writes without an explicit mode, precisely *because* `ask` is the
/// default. So the gap is made loud instead of silent.
///
/// Only fires when `--mode` was **omitted** — someone who typed
/// `--mode ask`/`--mode bypass` has made a choice and does not need nagging.
///
/// Split from the printing so the condition is unit-testable without
/// capturing stderr.
/// Build the [`RunStepPolicy`] for a workflow run from the resolved mode
/// string and config.
///
/// `ask` resolves to `Bypass` here, deliberately and for the same reason
/// [`should_warn_ask_is_bypass`] documents for agent tool calls: a
/// workflow step has no operator to answer a prompt, so a genuinely
/// prompting `ask` would hang every scheduled run. Refusing instead
/// would be worse for `run:` than for agent tools, not better — a `run:`
/// command is declared in reviewed workflow YAML, whereas an agent's
/// `bash` call is invented by the model at runtime. Gating the
/// author-declared one more strictly makes no sense.
///
/// The real protection is `[workflow].run_step_enabled`, which defaults
/// to false and which `bypass` cannot override.
pub(crate) fn run_step_policy_for(
    mode: rupu_tools::PermissionMode,
    cfg: &rupu_config::Config,
    workspace_path: PathBuf,
) -> RunStepPolicy {
    use rupu_tools::PermissionMode;
    let mode = match mode {
        PermissionMode::Readonly => PermissionMode::Readonly,
        // `Ask` included: see the doc comment above.
        PermissionMode::Ask | PermissionMode::Bypass => PermissionMode::Bypass,
    };
    RunStepPolicy {
        mode,
        config: cfg.workflow.clone(),
        workspace_root: workspace_path,
    }
}

/// Operator-facing description of a `run:` step's resolved command.
///
/// Shows the argv that will ACTUALLY execute, not the template that
/// produced it. Env KEYS are listed; env VALUES never are — they carry
/// API keys (`CYBERGYM_API_KEY`, `CYBERBENCH_RELEASE_KEY`).
pub fn render_run_step_prompt(
    step_id: &str,
    cmd: &str,
    args: &[String],
    cwd: &std::path::Path,
    env_keys: &[String],
) -> String {
    let argv = std::iter::once(cmd.to_string())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    let mut s = format!(
        "run step `{step_id}` will execute:\n  {argv}\n  cwd: {}\n",
        cwd.display()
    );
    if !env_keys.is_empty() {
        s.push_str(&format!("  env: {}\n", env_keys.join(", ")));
    }
    s
}

fn should_warn_ask_is_bypass(mode: Option<&str>, mode_str: &str) -> bool {
    mode.is_none() && mode_str == "ask"
}

fn warn_if_ask_mode_is_effectively_bypass(mode: Option<&str>, mode_str: &str) {
    if should_warn_ask_is_bypass(mode, mode_str) {
        eprintln!(
            "warning: --mode not set; workflow steps run at `bypass` \
             (there is no operator to answer `ask` mid-run).\n         \
             Pass --mode readonly to deny bash/write_file/edit_file and `run:` steps."
        );
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn a_workflow_gen_request_names_both_layers_agents_and_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("global");
        let project = tmp.path().join("repo/.rupu");
        std::fs::create_dir_all(global.join("agents")).unwrap();
        std::fs::write(
            global.join("agents/writer.md"),
            "---\nname: writer\nprovider: anthropic\nmodel: m\n---\nbody\n",
        )
        .unwrap();
        std::fs::create_dir_all(global.join("skills/pdf")).unwrap();
        std::fs::create_dir_all(project.join("skills/notes")).unwrap();
        let req = super::workflow_gen_request(
            &global,
            Some(&project),
            "d".into(),
            "p".into(),
            "m".into(),
        );
        assert_eq!(req.available_agents, ["writer"]);
        assert_eq!(req.available_skills, ["notes", "pdf"]);
    }

    /// `rupu workflow run`'s agentiflow-unit flags: the engagement selection
    /// (comma-separated or repeated, plus its plural alias) and the hidden
    /// `--fleet-run-dir` / `--fleet-participant` pair.
    #[test]
    fn workflow_run_parses_engagement_and_fleet_flags() {
        let cli = crate::Cli::try_parse_from([
            "rupu",
            "workflow",
            "run",
            "w",
            "--engagement-profile",
            "network,web",
            "--fleet-run-dir",
            "/x/af_123",
            "--fleet-participant",
            "p",
        ])
        .unwrap();
        match cli.command {
            crate::Cmd::Workflow {
                action:
                    super::Action::Run {
                        name,
                        engagement_profiles,
                        fleet_run_dir,
                        fleet_participant,
                        ..
                    },
            } => {
                assert_eq!(name.as_deref(), Some("w"));
                assert_eq!(engagement_profiles, vec!["network", "web"]);
                assert_eq!(
                    fleet_run_dir.as_deref(),
                    Some(std::path::Path::new("/x/af_123"))
                );
                assert_eq!(fleet_participant.as_deref(), Some("p"));
            }
            other => panic!("expected Workflow(Run), got {other:?}"),
        }

        // The plural alias and a repeated flag both accumulate.
        let cli = crate::Cli::try_parse_from([
            "rupu",
            "workflow",
            "run",
            "w",
            "--engagement-profiles",
            "binary",
            "--engagement-profile",
            "web",
        ])
        .unwrap();
        match cli.command {
            crate::Cmd::Workflow {
                action:
                    super::Action::Run {
                        engagement_profiles,
                        ..
                    },
            } => assert_eq!(engagement_profiles, vec!["binary", "web"]),
            other => panic!("expected Workflow(Run), got {other:?}"),
        }
    }

    /// Without the new flags the parse is what it always was: no engagement,
    /// no fleet attachment — so the run is unchanged.
    #[test]
    fn workflow_run_without_the_new_flags_selects_nothing() {
        let cli = crate::Cli::try_parse_from(["rupu", "workflow", "run", "w"]).unwrap();
        match cli.command {
            crate::Cmd::Workflow {
                action:
                    super::Action::Run {
                        engagement_profiles,
                        fleet_run_dir,
                        fleet_participant,
                        ..
                    },
            } => {
                assert!(engagement_profiles.is_empty());
                assert!(fleet_run_dir.is_none());
                assert!(fleet_participant.is_none());
            }
            other => panic!("expected Workflow(Run), got {other:?}"),
        }
    }

    /// `--file` stands in for the name (and only for the name): it parses
    /// alone, and neither a name nor a run target may accompany it.
    #[test]
    fn workflow_run_file_replaces_the_name() {
        let cli =
            crate::Cli::try_parse_from(["rupu", "workflow", "run", "--file", "/x/w.yaml"]).unwrap();
        match cli.command {
            crate::Cmd::Workflow {
                action:
                    super::Action::Run {
                        name, file, target, ..
                    },
            } => {
                assert!(name.is_none());
                assert!(target.is_none());
                assert_eq!(file.as_deref(), Some(std::path::Path::new("/x/w.yaml")));
            }
            other => panic!("expected Workflow(Run), got {other:?}"),
        }
        // Neither a name nor --file: the name stays required.
        assert!(crate::Cli::try_parse_from(["rupu", "workflow", "run"]).is_err());
        // A name, or a name + target, alongside --file is ambiguous.
        assert!(crate::Cli::try_parse_from([
            "rupu",
            "workflow",
            "run",
            "w",
            "--file",
            "/x/w.yaml"
        ])
        .is_err());
        assert!(crate::Cli::try_parse_from([
            "rupu",
            "workflow",
            "run",
            "w",
            "github:o/r",
            "--file",
            "/x/w.yaml"
        ])
        .is_err());
    }

    /// The run dir and participant come as a pair, as on `rupu run`.
    #[test]
    fn workflow_run_fleet_flags_come_as_a_pair() {
        assert!(crate::Cli::try_parse_from([
            "rupu",
            "workflow",
            "run",
            "w",
            "--fleet-run-dir",
            "/x/af_123",
        ])
        .is_err());
        assert!(crate::Cli::try_parse_from([
            "rupu",
            "workflow",
            "run",
            "w",
            "--fleet-participant",
            "p",
        ])
        .is_err());
    }

    /// The agentiflow scope is the run dir's name; no flags is the empty
    /// overlay (the workflow's own scope, no engagement) that autoflow and
    /// every other caller pass.
    #[test]
    fn fleet_overlay_scope_is_the_run_dir_name() {
        use super::FleetRunOverlay;
        let overlay = FleetRunOverlay::from_flags(
            vec!["network".into()],
            Some(std::path::Path::new("/g/agentiflows/af_123")),
        )
        .unwrap();
        assert_eq!(overlay.scope_name.as_deref(), Some("af_123"));
        assert_eq!(overlay.engagement_profiles, vec!["network"]);

        assert_eq!(
            FleetRunOverlay::from_flags(Vec::new(), None).unwrap(),
            FleetRunOverlay::default(),
            "no flags must be the empty overlay"
        );
        assert_eq!(FleetRunOverlay::default().scope_name, None);
        assert!(FleetRunOverlay::default().engagement_profiles.is_empty());

        // A path with no final component cannot name a scope: refuse it
        // rather than pool findings under an empty name.
        assert!(FleetRunOverlay::from_flags(Vec::new(), Some(std::path::Path::new("/"))).is_err());
    }

    #[test]
    fn run_step_prompt_shows_resolved_argv_and_hides_env_values() {
        let prompt = super::render_run_step_prompt(
            "score",
            "python3",
            &["tools/score.py".into(), "fixtures/kr/001".into()],
            std::path::Path::new("/work"),
            &["CYBERBENCH_RELEASE_KEY".into()],
        );
        assert!(prompt.contains("python3 tools/score.py fixtures/kr/001"));
        assert!(prompt.contains("/work"));
        assert!(prompt.contains("CYBERBENCH_RELEASE_KEY"));
        assert!(
            !prompt.contains("release-secret"),
            "env VALUES must never be printed"
        );
    }

    #[test]
    fn run_step_policy_maps_modes() {
        use rupu_tools::PermissionMode;
        let cfg = rupu_config::Config::default();
        let wp = std::path::PathBuf::from("/w");

        // readonly denies; ask and bypass both allow, matching how agent
        // tool calls already resolve in a workflow (no operator mid-run).
        assert_eq!(
            super::run_step_policy_for(PermissionMode::Readonly, &cfg, wp.clone()).mode,
            PermissionMode::Readonly
        );
        assert_eq!(
            super::run_step_policy_for(PermissionMode::Ask, &cfg, wp.clone()).mode,
            PermissionMode::Bypass
        );
        assert_eq!(
            super::run_step_policy_for(PermissionMode::Bypass, &cfg, wp).mode,
            PermissionMode::Bypass
        );
    }

    #[test]
    fn run_step_policy_carries_the_workspace_config() {
        // The workspace opt-in must reach the runner; if this regresses,
        // run: steps silently stay disabled (or silently become enabled).
        let mut cfg = rupu_config::Config::default();
        cfg.workflow.run_step_enabled = true;
        cfg.workflow.run_step_allowlist = vec!["python3".into()];
        let p = super::run_step_policy_for(
            rupu_tools::PermissionMode::Bypass,
            &cfg,
            std::path::PathBuf::from("/w"),
        );
        assert!(p.config.run_step_enabled);
        assert!(p.config.allows("python3"));
        assert!(!p.config.allows("bash"));
    }

    use super::*;
    use chrono::Utc;
    use rupu_orchestrator::{RunRecord, RunStatus};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn live_view_gate_defaults_on_for_tty() {
        // Run env-sensitive assertions under one test so the global
        // `RUPU_LIVE_VIEW` mutation is not racing parallel tests.
        let prev = std::env::var("RUPU_LIVE_VIEW").ok();
        std::env::remove_var("RUPU_LIVE_VIEW");

        // tty + not plain + no env override => default ON.
        assert!(live_view_enabled(true, false));
        // --plain forces the line printer even on a tty.
        assert!(!live_view_enabled(true, true));
        // non-tty always uses the line printer.
        assert!(!live_view_enabled(false, false));
        assert!(!live_view_enabled(false, true));

        // RUPU_LIVE_VIEW=0 / false is an OFF escape hatch.
        std::env::set_var("RUPU_LIVE_VIEW", "0");
        assert!(!live_view_enabled(true, false));
        std::env::set_var("RUPU_LIVE_VIEW", "false");
        assert!(!live_view_enabled(true, false));
        // Any other value leaves the default-on view enabled.
        std::env::set_var("RUPU_LIVE_VIEW", "1");
        assert!(live_view_enabled(true, false));

        match prev {
            Some(v) => std::env::set_var("RUPU_LIVE_VIEW", v),
            None => std::env::remove_var("RUPU_LIVE_VIEW"),
        }
    }

    /// The issue summary's outcome clause: paused / completed / cancelled,
    /// and nothing for a hard failure (not posted).
    #[test]
    fn run_summary_outcome_reports_paused_completed_and_cancelled() {
        let completed = OrchestratorRunResult {
            step_results: vec![Default::default(), Default::default()],
            run_id: "run_x".into(),
            awaiting: None,
            handed_off_to: None,
        };
        assert_eq!(
            run_summary_outcome(&Ok(completed.clone())).as_deref(),
            Some("completed (2 steps)")
        );
        let paused = OrchestratorRunResult {
            awaiting: Some(rupu_orchestrator::runner::AwaitingInfo {
                step_id: "review".into(),
                prompt: "ok?".into(),
                expires_at: None,
                reason: rupu_orchestrator::runner::PauseReason::Approval,
                resume_seed: Vec::new(),
                fanout_completed_units: BTreeMap::new(),
                gates: Vec::new(),
                paused_steps: Vec::new(),
            }),
            ..completed
        };
        assert_eq!(
            run_summary_outcome(&Ok(paused)).as_deref(),
            Some("paused at step `review` awaiting approval")
        );
        let cancelled: anyhow::Error = RunWorkflowError::RunCancelled { aborted: 0 }.into();
        assert!(run_was_cancelled(&cancelled));
        assert_eq!(
            run_summary_outcome(&Err(cancelled)).as_deref(),
            Some("cancelled")
        );
        // Through a context layer too (the CLI wraps errors on the way up).
        let wrapped = anyhow::Error::from(RunWorkflowError::RunCancelled { aborted: 2 })
            .context("resume run_x");
        assert!(run_was_cancelled(&wrapped));
        let failed: anyhow::Error = RunWorkflowError::Io(std::io::Error::other("disk")).into();
        assert!(!run_was_cancelled(&failed));
        assert_eq!(run_summary_outcome(&Err(failed)), None);
    }

    fn sample_run_record(status: RunStatus, runner_pid: Option<u32>) -> RunRecord {
        RunRecord {
            customer: None,
            id: "run_test_cancel".into(),
            workflow_name: "sample".into(),
            status,
            inputs: BTreeMap::new(),
            event: None,
            workspace_id: "ws_test".into(),
            workspace_path: PathBuf::from("/tmp/workspace"),
            transcript_dir: PathBuf::from("/tmp/transcripts"),
            started_at: Utc::now(),
            finished_at: None,
            error_message: None,
            awaiting: Vec::new(),
            awaiting_step_id: Some("step_approve".into()),
            approval_prompt: Some("approve?".into()),
            awaiting_since: Some(Utc::now()),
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
            runner_pid,
            source_wake_id: None,
            active_step_id: Some("step_run".into()),
            active_step_kind: None,
            active_step_agent: Some("writer".into()),
            active_step_transcript_path: Some(PathBuf::from("/tmp/transcripts/step.jsonl")),
            final_output: None,
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        }
    }

    fn prepared_for(rec: &RunRecord) -> PreparedRun {
        PreparedRun {
            version: PreparedRun::VERSION,
            run_id: rec.id.clone(),
            backend_id: "local_worktree".into(),
            workspace_path: rec.workspace_path.clone(),
            project_root: None,
            repo_ref: None,
            issue_ref: None,
            workspace_strategy: None,
            worker_id: Some("worker-1".into()),
        }
    }

    /// The attach loop's printer ending in a panic is handled like one
    /// ending in an error: `Detached`, so the loop still waits for the
    /// runner and ends through the summary and the portable-metadata
    /// persist. Before, the panic returned out of the invocation on the
    /// spot, the runner abandoned mid-run and nothing persisted.
    #[tokio::test]
    async fn a_printer_that_panicked_or_failed_detaches_from_the_run() {
        use crate::output::workflow_printer::AttachOutcome;
        let panicked = tokio::task::spawn_blocking(|| -> io::Result<AttachOutcome> {
            panic!("a printer bug")
        })
        .await;
        assert!(matches!(printer_outcome(panicked), AttachOutcome::Detached));
        let failed = tokio::task::spawn_blocking(|| -> io::Result<AttachOutcome> {
            Err(io::Error::other("a printer error"))
        })
        .await;
        assert!(matches!(printer_outcome(failed), AttachOutcome::Detached));
        let done = tokio::task::spawn_blocking(|| -> io::Result<AttachOutcome> {
            Ok(AttachOutcome::Done)
        })
        .await;
        assert!(matches!(printer_outcome(done), AttachOutcome::Done));
    }

    /// A cancelled run in a store of its own: status, message and terminal
    /// time set, as a cancel writes them.
    fn cancelled_run_in(tmp: &std::path::Path) -> (rupu_orchestrator::RunStore, RunRecord) {
        let store = rupu_orchestrator::RunStore::new(tmp.join("runs"));
        let mut rec = sample_run_record(RunStatus::Cancelled, None);
        rec.error_message = Some("cancelled by operator".into());
        rec.finished_at = Some(Utc::now());
        store
            .create(rec.clone(), "name: sample\nsteps: []\n")
            .unwrap();
        (store, rec)
    }

    /// The portable metadata lands on a cancelled run too — `source_wake_id`
    /// is what labels its trigger in `rupu workflow runs` and the CP — and
    /// the cancel is kept: only those four fields are touched, and the
    /// result reports the cancel.
    #[tokio::test]
    async fn portable_metadata_lands_on_a_cancelled_run_and_keeps_the_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, rec) = cancelled_run_in(tmp.path());
        let (path, result) =
            persist_portable_run_metadata(&store, &prepared_for(&rec), Some("wake_42"))
                .await
                .unwrap()
                .expect("the run exists");
        assert!(path.is_file(), "the manifest was written");
        assert_eq!(
            result.status,
            RunResultStatus::Failed,
            "a cancel reports as failed"
        );
        assert_eq!(result.source_wake_id.as_deref(), Some("wake_42"));
        let on_disk = store.load(&rec.id).unwrap();
        assert_eq!(on_disk.status, RunStatus::Cancelled);
        assert_eq!(
            on_disk.error_message.as_deref(),
            Some("cancelled by operator")
        );
        assert_eq!(on_disk.finished_at, rec.finished_at);
        assert_eq!(on_disk.source_wake_id.as_deref(), Some("wake_42"));
        assert_eq!(on_disk.backend_id.as_deref(), Some("local_worktree"));
        assert_eq!(on_disk.worker_id.as_deref(), Some("worker-1"));
        assert_eq!(
            on_disk.artifact_manifest_path.as_deref(),
            Some(path.as_path())
        );
    }

    /// The operator's cancel from the attached live view ends the run
    /// `Cancelled` on disk and persists its portable metadata like any
    /// other ending: the four fields and the manifest are there, and the
    /// summary names the manifest.
    #[tokio::test]
    async fn the_operator_s_cancel_persists_the_metadata_too() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = sample_run_record(RunStatus::Running, None);
        store
            .create(rec.clone(), "name: sample\nsteps: []\n")
            .unwrap();
        let summary = finish_operator_cancel(&store, &prepared_for(&rec), Some("wake_42"), &rec.id)
            .await
            .unwrap();
        let on_disk = store.load(&rec.id).unwrap();
        assert_eq!(on_disk.status, RunStatus::Cancelled);
        assert_eq!(on_disk.source_wake_id.as_deref(), Some("wake_42"));
        assert_eq!(on_disk.backend_id.as_deref(), Some("local_worktree"));
        assert_eq!(on_disk.worker_id.as_deref(), Some("worker-1"));
        let manifest = on_disk
            .artifact_manifest_path
            .expect("the manifest path is recorded");
        assert!(manifest.is_file(), "the manifest was written");
        assert_eq!(
            summary.artifact_manifest_path.as_deref(),
            Some(manifest.as_path())
        );
        assert_eq!(summary.run_id, rec.id);
        assert_eq!(summary.awaiting_step_id, None);
    }

    /// The operator's `x` landing on a run that is already over — it
    /// completed, or another process cancelled it, between the printer's
    /// last poll and the key — is refused as already terminal, and the run
    /// still gets its portable metadata: it is persisted whatever the cancel
    /// returned, and the cancel's own error is what the caller gets. Before,
    /// the refused cancel returned first, so the finished run had no
    /// `source_wake_id` and was labelled `manual`.
    #[tokio::test]
    async fn the_operator_s_cancel_persists_the_metadata_even_when_the_cancel_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let mut rec = sample_run_record(RunStatus::Completed, None);
        rec.finished_at = Some(Utc::now());
        store
            .create(rec.clone(), "name: sample\nsteps: []\n")
            .unwrap();
        let err = finish_operator_cancel(&store, &prepared_for(&rec), Some("wake_42"), &rec.id)
            .await
            .expect_err("the cancel is refused: the run is already terminal");
        assert!(
            err.to_string().contains("already terminal (completed)"),
            "the cancel's own error, not a metadata one: {err:#}"
        );
        let on_disk = store.load(&rec.id).unwrap();
        assert_eq!(on_disk.status, RunStatus::Completed, "the ending is kept");
        assert_eq!(on_disk.finished_at, rec.finished_at);
        assert_eq!(on_disk.source_wake_id.as_deref(), Some("wake_42"));
        assert_eq!(on_disk.backend_id.as_deref(), Some("local_worktree"));
        assert_eq!(on_disk.worker_id.as_deref(), Some("worker-1"));
        assert!(
            on_disk.artifact_manifest_path.is_some_and(|p| p.is_file()),
            "the manifest was written and recorded"
        );
    }

    /// A run that ended in an error — here cancelled mid-run — still gets
    /// its portable metadata: the invocation persists it before it returns
    /// the error, and the caller still gets the run's error.
    #[tokio::test]
    async fn the_invocation_persists_the_metadata_on_the_error_path_too() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, rec) = cancelled_run_in(tmp.path());
        let err = finish_invocation(
            &store,
            &prepared_for(&rec),
            Some("wake_42"),
            Err(RunWorkflowError::RunCancelled { aborted: 0 }.into()),
        )
        .await
        .expect_err("the run's error is the caller's");
        assert!(
            run_was_cancelled(&err),
            "the cancel, not a metadata error: {err:#}"
        );
        let on_disk = store.load(&rec.id).unwrap();
        assert_eq!(on_disk.status, RunStatus::Cancelled);
        assert_eq!(on_disk.source_wake_id.as_deref(), Some("wake_42"));
        assert_eq!(on_disk.backend_id.as_deref(), Some("local_worktree"));
        assert_eq!(on_disk.worker_id.as_deref(), Some("worker-1"));
        assert!(
            on_disk.artifact_manifest_path.is_some_and(|p| p.is_file()),
            "the manifest was written and recorded"
        );
    }

    #[test]
    fn resume_blocked_by_live_runner_covers_all_cases() {
        let own_pid = std::process::id();

        // No recorded runner_pid → nothing to be blocked by.
        assert_eq!(resume_blocked_by_live_runner(None, own_pid), None);

        // The recorded pid IS us (e.g. an in-process resume) → not a
        // foreign live process, safe to resume.
        assert_eq!(resume_blocked_by_live_runner(Some(own_pid), own_pid), None);

        // A dead pid (process no longer running) → safe to resume.
        // u32::MAX is not a valid pid on any supported platform.
        let dead_pid = u32::MAX;
        assert!(!rupu_orchestrator::runs::pid_is_running(dead_pid));
        assert_eq!(resume_blocked_by_live_runner(Some(dead_pid), own_pid), None);

        // A live, FOREIGN pid → blocked. Use our own process's pid as the
        // "live" pid but pass a different `own_pid` sentinel so the guard
        // sees it as a foreign live runner.
        let live_pid = own_pid;
        let different_own_pid = own_pid.wrapping_add(1);
        assert_ne!(live_pid, different_own_pid);
        assert!(rupu_orchestrator::runs::pid_is_running(live_pid));
        assert_eq!(
            resume_blocked_by_live_runner(Some(live_pid), different_own_pid),
            Some(live_pid)
        );
    }

    #[tokio::test]
    async fn pause_marker_poller_trips_token_when_marker_appears() {
        // The delivery mechanism for a pause requested against a detached
        // run process: the poller watches `RunStore::pause_marker_exists`
        // and trips `token` once the marker file shows up.
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let run_id = "run_poll_test".to_string();
        let token = tokio_util::sync::CancellationToken::new();

        let handle = spawn_pause_marker_poller(store.clone(), run_id.clone(), token.clone());

        // No marker yet — give the poller a couple of ticks; it must not
        // trip the token on its own.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!token.is_cancelled());

        store.set_pause_marker(&run_id).unwrap();

        // Poll interval is 250ms; wait up to ~1s for the poller to notice.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !token.is_cancelled() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(token.is_cancelled());

        handle.abort();
    }

    #[tokio::test]
    async fn cancel_with_store_marks_running_run_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let record = sample_run_record(RunStatus::Running, Some(999_999));
        store.create(record, "name: sample\nsteps: []\n").unwrap();

        let outcome = cancel_with_store(&store, "run_test_cancel", "cancelled by operator")
            .await
            .unwrap();
        assert_eq!(
            outcome,
            CancelOutcome::MarkedCancelled {
                pid: Some(999_999),
                was_running: false,
            }
        );

        let persisted = store.load("run_test_cancel").unwrap();
        assert_eq!(persisted.status, RunStatus::Cancelled);
        assert_eq!(
            persisted.error_message.as_deref(),
            Some("cancelled by operator")
        );
        assert!(persisted.finished_at.is_some());
        assert_eq!(persisted.runner_pid, None);
        assert_eq!(persisted.awaiting_step_id, None);
        assert_eq!(persisted.active_step_id, None);
        assert_eq!(persisted.active_step_agent, None);
        assert_eq!(persisted.active_step_transcript_path, None);
    }

    #[tokio::test]
    async fn delete_run_requires_force() {
        let err = delete_run("run_x", false).await.unwrap_err();
        assert!(err.to_string().contains("--force"));
    }

    // I2 (final-review finding): `rupu workflow delete-run --force` must
    // still refuse a non-terminal run — `--force` only bypasses the missing
    // flag `bail!` above, it never authorized deleting a live run's
    // directory out from under the process still writing it. Before this
    // fix `delete_run` called `store.delete` directly with no such guard,
    // which the SSH `HostConnector::delete_run` path inherited verbatim.
    #[test]
    fn delete_run_with_store_refuses_non_terminal_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let record = sample_run_record(RunStatus::Running, Some(999_999));
        store.create(record, "name: sample\nsteps: []\n").unwrap();

        let err = delete_run_with_store(&store, "run_test_cancel").unwrap_err();
        assert!(
            err.to_string().contains("not terminal"),
            "unexpected error: {err}"
        );

        // The run directory must survive the refused delete.
        assert!(store.load("run_test_cancel").is_ok());
    }

    #[test]
    fn delete_run_with_store_allows_terminal_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let record = sample_run_record(RunStatus::Completed, None);
        store.create(record, "name: sample\nsteps: []\n").unwrap();

        delete_run_with_store(&store, "run_test_cancel").unwrap();

        assert!(store.load("run_test_cancel").is_err());
    }

    #[tokio::test]
    async fn cancel_with_store_rejects_awaiting_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let record = sample_run_record(RunStatus::AwaitingApproval, None);
        store.create(record, "name: sample\nsteps: []\n").unwrap();

        let outcome = cancel_with_store(&store, "run_test_cancel", "cancelled by operator")
            .await
            .unwrap();
        assert_eq!(outcome, CancelOutcome::RejectedAwaitingApproval);

        let persisted = store.load("run_test_cancel").unwrap();
        assert_eq!(persisted.status, RunStatus::Rejected);
        assert_eq!(
            persisted.error_message.as_deref(),
            Some("rejected: cancelled by operator")
        );
    }

    #[tokio::test]
    async fn pause_with_store_marks_running_run_paused_and_writes_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let record = sample_run_record(RunStatus::Running, Some(999_999));
        store.create(record, "name: sample\nsteps: []\n").unwrap();

        pause_with_store(&store, "run_test_cancel").await.unwrap();

        let persisted = store.load("run_test_cancel").unwrap();
        assert_eq!(persisted.status, RunStatus::Paused);
        assert!(
            store.pause_marker_exists("run_test_cancel"),
            "pause_with_store must deliver the marker so a detached runner honors it"
        );
    }

    #[tokio::test]
    async fn pause_with_store_rejects_terminal_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let record = sample_run_record(RunStatus::Completed, None);
        store.create(record, "name: sample\nsteps: []\n").unwrap();

        let err = pause_with_store(&store, "run_test_cancel")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already terminal"));
        assert!(
            !store.pause_marker_exists("run_test_cancel"),
            "a rejected pause must not write the marker"
        );
    }

    #[tokio::test]
    async fn pause_with_store_rejects_already_paused_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let record = sample_run_record(RunStatus::Paused, None);
        store.create(record, "name: sample\nsteps: []\n").unwrap();

        let err = pause_with_store(&store, "run_test_cancel")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("only a running run can be paused"));
    }

    // ── live view outlives the runner at an approval gate ───────────────

    fn gate_result(run_id: &str, reason: rupu_orchestrator::PauseReason) -> OrchestratorRunResult {
        OrchestratorRunResult {
            step_results: Vec::new(),
            run_id: run_id.to_string(),
            awaiting: Some(rupu_orchestrator::AwaitingInfo {
                step_id: "step_approve".into(),
                prompt: "approve?".into(),
                expires_at: None,
                reason,
                resume_seed: Vec::new(),
                paused_steps: Vec::new(),
                fanout_completed_units: Default::default(),
                gates: Vec::new(),
            }),
            handed_off_to: None,
        }
    }

    #[test]
    fn the_live_view_outlives_the_runner_only_at_an_approval_gate() {
        use rupu_orchestrator::PauseReason;
        assert!(parked_at_gate(&gate_result("r", PauseReason::Approval)));
        // A cooperative pause ends the view with the run (it resumes elsewhere).
        assert!(!parked_at_gate(&gate_result("r", PauseReason::Manual)));
        let mut done = gate_result("r", PauseReason::Approval);
        done.awaiting = None;
        assert!(!parked_at_gate(&done));
    }

    #[test]
    fn settle_awaiting_clears_a_gate_decided_in_view_but_keeps_a_parked_one() {
        use rupu_orchestrator::PauseReason;
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        let store = rupu_orchestrator::RunStore::new(runs.clone());
        let mut rec = sample_run_record(RunStatus::AwaitingApproval, None);
        rec.id = "run_settle".into();
        store
            .create(rec.clone(), "name: sample\nsteps: []\n")
            .unwrap();

        // Still parked (the operator quit the view): keep reporting it.
        let mut result = gate_result("run_settle", PauseReason::Approval);
        settle_awaiting(&mut result, &runs);
        assert!(result.awaiting.is_some());

        // Approved in-view: the record moved on, so the result must not claim
        // the run is still awaiting approval.
        store
            .approve_gate("run_settle", "op", Utc::now(), None)
            .unwrap();
        settle_awaiting(&mut result, &runs);
        assert!(result.awaiting.is_none());

        // An unreadable record changes nothing.
        let mut other = gate_result("run_missing", PauseReason::Approval);
        settle_awaiting(&mut other, &runs);
        assert!(other.awaiting.is_some());
    }

    /// The refusal names what the run is now: a cancel, with its reason,
    /// or another status.
    #[test]
    fn resume_refused_by_status_change_names_the_cancel() {
        let mut cancelled = sample_run_record(RunStatus::Cancelled, None);
        cancelled.error_message = Some("stop it".into());
        let err = resume_refused_by_status_change("run_x", RunStatus::Paused, &cancelled);
        assert_eq!(
            err.to_string(),
            "run run_x was cancelled before it could resume: stop it (it was `paused` when loaded); not starting it"
        );
        let running = sample_run_record(RunStatus::Running, Some(1));
        let err = resume_refused_by_status_change("run_x", RunStatus::Paused, &running);
        assert_eq!(
            err.to_string(),
            "run run_x is now `running` (it was `paused` when loaded); not resuming it"
        );
    }

    /// A manual pause leaves the paused step in `awaiting_step_id` (no
    /// prompt) — the web reads that as a parked gate. Taking the run back
    /// must clear it, or a running run shows "Awaiting approval".
    #[test]
    fn mark_resumed_clears_the_pause_leftovers() {
        let mut record = sample_run_record(RunStatus::Paused, Some(4242));
        record.awaiting_step_id = Some("assess".into());
        record.awaiting_since = Some(Utc::now());
        record.error_message = Some("runner process 4242 is no longer alive".into());
        // A resumed failed run must not keep its old failure cause.
        record.cause = Some(rupu_transcript::OutcomeRecord {
            id: "o1".into(),
            class: "refusal".into(),
            severity: rupu_transcript::Severity::Error,
            title: "refused".into(),
            detail: None,
            error_class: None,
            wire: serde_json::Value::Null,
        });
        record.finished_at = Some(Utc::now());
        // The web asked to resume this pause; a worker holds the claim.
        record.resume_requested_at = Some(Utc::now());
        record.resume_mode = Some("bypass".into());
        record.resume_gate_id = Some("assess".into());
        record.resume_approver = Some("web".into());
        let claimed_at = Utc::now();
        record.resume_claimed_at = Some(claimed_at);
        record.resume_claimed_by = Some("worker".into());

        mark_resumed(&mut record, 7);

        assert_eq!(record.status, RunStatus::Running);
        assert_eq!(record.runner_pid, Some(7));
        assert_eq!(record.awaiting_step_id, None);
        assert_eq!(record.awaiting_since, None);
        assert_eq!(record.approval_prompt, None);
        assert_eq!(record.expires_at, None);
        assert!(record.awaiting.is_empty());
        assert_eq!(record.error_message, None);
        assert_eq!(record.cause, None);
        assert_eq!(record.finished_at, None);
        assert_eq!(record.resume_requested_at, None);
        assert_eq!(record.resume_mode, None);
        assert_eq!(record.resume_gate_id, None);
        assert_eq!(record.resume_approver, None);
        assert_eq!(
            (
                record.resume_claimed_at,
                record.resume_claimed_by.as_deref()
            ),
            (Some(claimed_at), Some("worker")),
            "the claim is the worker's to give back"
        );
    }

    /// The marker is consumed by the flip, under the run lock — not by
    /// what the resume read when it loaded the run. A web resume request
    /// recorded between that load and the flip asks for the very pause the
    /// flip resumes; left on the run, the resume worker would approve the
    /// run's next gate as "web". Driven exactly, as in
    /// `resume_refuses_a_run_cancelled_since_it_was_loaded`: the test holds
    /// `run.json.lock` while the resume loads the run (no marker yet) and
    /// passes its guards, records the request, then releases the lock the
    /// flip waits on. The run parks at its gate with no request left.
    #[tokio::test(flavor = "multi_thread")]
    async fn resume_consumes_a_web_resume_request_recorded_since_it_loaded_the_run() {
        let _env = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("RUPU_HOME", tmp.path());
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let mut record = sample_run_record(RunStatus::Paused, None);
        record.workspace_path = tmp.path().join("workspace");
        record.transcript_dir = tmp.path().join("transcripts");
        std::fs::create_dir_all(&record.workspace_path).unwrap();
        store
            .create(
                record.clone(),
                "name: sample\nsteps:\n  - id: gate\n    approval:\n      prompt: ship?\n",
            )
            .unwrap();
        store.set_pause_marker(&record.id).unwrap();

        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(
                tmp.path()
                    .join("runs")
                    .join(&record.id)
                    .join("run.json.lock"),
            )
            .unwrap();
        rustix::fs::flock(&lock_file, rustix::fs::FlockOperation::LockExclusive).unwrap();

        let run_id = record.id.clone();
        let resume =
            tokio::spawn(async move { resume_run(&run_id, None, true, false, false).await });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while store.pause_marker_exists(&record.id) {
            assert!(
                std::time::Instant::now() < deadline,
                "the resume never got past its guards"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            !resume.is_finished(),
            "the resume is still in flight (its flip waits on the lock)"
        );
        // What `request_resume_approval` writes for a `Paused` run, landing
        // before the flip takes the lock.
        let mut marked = store.load(&record.id).unwrap();
        assert_eq!(marked.status, RunStatus::Paused);
        marked.resume_requested_at = Some(Utc::now());
        marked.resume_mode = Some("bypass".into());
        marked.resume_approver = Some("web".into());
        store.update(&marked).unwrap();
        drop(lock_file);

        resume.await.unwrap().expect("the resume runs to its gate");
        let reloaded = store.load(&record.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(reloaded.awaiting_step_id.as_deref(), Some("gate"));
        assert_eq!(
            (
                reloaded.resume_requested_at,
                reloaded.resume_mode.as_deref(),
                reloaded.resume_approver.as_deref(),
            ),
            (None, None, None),
            "the request was for the pause the flip resumed"
        );
        assert!(store
            .list_pending_resume(Utc::now() + chrono::Duration::seconds(1))
            .unwrap()
            .is_empty());
        std::env::remove_var("RUPU_HOME");
    }

    /// `workflow resume` looks the run's customer up from the launch's
    /// persisted `<run>/customer_dir`, not from `workspace_path` (here an
    /// unassigned directory, as an autoflow issue worktree or a temp clone
    /// is). Observed as the account the resumed step ran on: the agent names
    /// no provider, the customer's layer sets `default_provider`. Without
    /// the file (a run that predates it) the lookup uses `workspace_path`,
    /// as before, and the step runs on the global default.
    #[tokio::test(flavor = "multi_thread")]
    async fn resume_takes_the_customer_from_the_persisted_launch_dir() {
        let _env = crate::test_support::ENV_LOCK.lock().await;
        for (keep_sidecar, expected) in [(true, "anthropic-acme"), (false, "anthropic")] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(home.join("agents")).unwrap();
            std::fs::write(
                home.join("agents/echo.md"),
                "---\nname: echo\nmodel: claude-sonnet-4-6\n---\nyou echo.",
            )
            .unwrap();
            std::fs::write(
                home.join("config.toml"),
                "default_provider = \"anthropic\"\n",
            )
            .unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            let customers = rupu_workspace::CustomerStore::new(&home);
            customers
                .create(
                    "acme",
                    &rupu_workspace::NewCustomer {
                        name: "Acme".into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            std::fs::write(
                customers.config_path("acme"),
                "default_provider = \"anthropic-acme\"\n[providers.anthropic-acme]\nkind = \"anthropic\"\n",
            )
            .unwrap();
            customers
                .assign("acme", rupu_workspace::ProjectRef::Path(&repo))
                .unwrap();

            let store = rupu_orchestrator::RunStore::new(home.join("runs"));
            let mut record = sample_run_record(RunStatus::Paused, None);
            record.id = format!("run_customer_dir_{keep_sidecar}");
            record.workspace_path = tmp.path().join("worktree");
            record.transcript_dir = tmp.path().join("transcripts");
            std::fs::create_dir_all(&record.workspace_path).unwrap();
            store
                .create(
                    record.clone(),
                    "name: sample\nsteps:\n  - id: a\n    agent: echo\n    actions: []\n    prompt: hi\n",
                )
                .unwrap();
            if keep_sidecar {
                store.write_customer_dir(&record.id, &repo).unwrap();
            }

            std::env::set_var("RUPU_HOME", &home);
            std::env::set_var(
                "RUPU_MOCK_PROVIDER_SCRIPT",
                r#"[{ "AssistantText": { "text": "done", "stop": "end_turn" } }]"#,
            );
            let result = resume_run(&record.id, Some("bypass"), true, false, false).await;
            std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
            std::env::remove_var("RUPU_HOME");
            result.expect("the resume runs to completion");

            let steps = store.read_step_results(&record.id).unwrap();
            let step = steps.iter().find(|s| s.step_id == "a").unwrap();
            let transcript = std::fs::read_to_string(&step.transcript_path).unwrap();
            let run_start = transcript.lines().next().unwrap();
            assert!(
                run_start.contains(&format!("\"provider\":\"{expected}\"")),
                "keep_sidecar={keep_sidecar}: {run_start}"
            );
        }
    }

    /// A cancel that lands between the resume's load and its flip to
    /// `Running` wins: the flip (a compare-and-swap under the run lock)
    /// finds `Cancelled`, the run does not start, and the resume fails
    /// saying so. Driven exactly: the test holds `run.json.lock` while the
    /// resume loads and passes its guards (observable: it clears the pause
    /// marker), writes the cancel, then releases the lock the flip is
    /// waiting on.
    #[tokio::test(flavor = "multi_thread")]
    async fn resume_refuses_a_run_cancelled_since_it_was_loaded() {
        let _env = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("RUPU_HOME", tmp.path());
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let mut record = sample_run_record(RunStatus::Paused, None);
        record.workspace_path = tmp.path().join("workspace");
        record.transcript_dir = tmp.path().join("transcripts");
        std::fs::create_dir_all(&record.workspace_path).unwrap();
        store
            .create(
                record.clone(),
                "name: sample\nsteps:\n  - id: only\n    agent: writer\n    prompt: hi\n",
            )
            .unwrap();
        store.set_pause_marker(&record.id).unwrap();

        // Another process holds the run lock — the cancel it is about to
        // write.
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(
                tmp.path()
                    .join("runs")
                    .join(&record.id)
                    .join("run.json.lock"),
            )
            .unwrap();
        rustix::fs::flock(&lock_file, rustix::fs::FlockOperation::LockExclusive).unwrap();

        let run_id = record.id.clone();
        let resume =
            tokio::spawn(async move { resume_run(&run_id, None, true, false, false).await });

        // Once the marker is gone, the resume has loaded the run as
        // `Paused` and passed its guards; its flip is next, and waits on
        // the lock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while store.pause_marker_exists(&record.id) {
            assert!(
                std::time::Instant::now() < deadline,
                "the resume never got past its guards"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            !resume.is_finished(),
            "the resume is still in flight (its flip waits on the lock)"
        );
        let mut cancelled = record.clone();
        cancelled.status = RunStatus::Cancelled;
        cancelled.error_message = Some("stop it".into());
        store.update(&cancelled).unwrap();
        drop(lock_file);

        let err = resume
            .await
            .unwrap()
            .expect_err("the resume must not start a cancelled run");
        assert!(
            err.to_string()
                .contains("was cancelled before it could resume")
                && err.to_string().contains("stop it"),
            "{err}"
        );
        let reloaded = store.load(&record.id).unwrap();
        assert_eq!(
            reloaded.status,
            RunStatus::Cancelled,
            "the cancel is preserved"
        );
        assert_eq!(reloaded.runner_pid, None, "the run never started");
        std::env::remove_var("RUPU_HOME");
    }

    /// `gate`, then a `run:` step appending to `inputs.ship`: whether the
    /// gate's path ran is a file on disk, not a status read.
    const GATE_SHIP: &str = "name: gate-ship\nsteps:\n  - id: gate\n    approval:\n      prompt: ship?\n  - id: ship\n    run:\n      cmd: sh\n      args: [\"-c\", \"echo ran >> {{ inputs.ship }}\"]\n";

    /// A `gate-ship` run parked at `gate`, under `home` (`RUPU_HOME`, with
    /// `run:` steps enabled). Returns the store and the `ship` marker path.
    fn parked_gate_ship_run(
        home: &std::path::Path,
        run_id: &str,
    ) -> (rupu_orchestrator::RunStore, PathBuf) {
        std::fs::write(
            home.join("config.toml"),
            "[workflow]\nrun_step_enabled = true\n",
        )
        .unwrap();
        std::env::set_var("RUPU_HOME", home);
        let workspace = home.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let ship = home.join("ship.txt");
        let mut rec = single_gate_awaiting_record(run_id, &workspace, Utc::now(), None);
        rec.workflow_name = "gate-ship".into();
        rec.inputs.insert("ship".into(), ship.display().to_string());
        let store = rupu_orchestrator::RunStore::new(home.join("runs"));
        store.create(rec, GATE_SHIP).unwrap();
        (store, ship)
    }

    /// The resume worker (or the gate sweep) spawned `workflow resume
    /// --if-unfinished` for a gate decision recorded on a run still waiting
    /// at the gate, and the run finished — completed by the runner that
    /// applied the decision, failed, rejected — before that resume claimed
    /// it. The late runner is refused, saying the run already finished, and
    /// nothing runs: re-entering the run would re-run the decided path (LLM
    /// cost, tool side effects) and overwrite the finished status. Driven
    /// exactly: the test holds `run.json.lock` while the resume loads the
    /// run (awaiting, with the decision) and rebuilds its runtime
    /// (observable: it opens the run's `events.jsonl`), finishes the run,
    /// then releases the lock the claim waits on. The same resume of a run
    /// nothing finished applies the decision and runs `ship`: what the
    /// refusals' "nothing ran" is measured against.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_resume_for_recorded_decisions_refuses_a_run_that_finished_before_it_claimed_it() {
        let _env = crate::test_support::ENV_LOCK.lock().await;
        crate::test_support::ensure_crypto_provider();
        for status in [RunStatus::Completed, RunStatus::Failed, RunStatus::Rejected] {
            let tmp = tempfile::tempdir().unwrap();
            let run_id = format!("run_late_{}", status.as_str());
            let (store, ship) = parked_gate_ship_run(tmp.path(), &run_id);
            store
                .request_resume_approval(&run_id, "web", None, Utc::now(), None)
                .unwrap();

            let lock_file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(tmp.path().join("runs").join(&run_id).join("run.json.lock"))
                .unwrap();
            rustix::fs::flock(&lock_file, rustix::fs::FlockOperation::LockExclusive).unwrap();

            let resume = {
                let run_id = run_id.clone();
                tokio::spawn(async move { resume_run(&run_id, None, true, true, false).await })
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !store.events_path(&run_id).exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the resume never rebuilt its runtime"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert!(
                !resume.is_finished(),
                "the resume is still in flight (its claim waits on the lock)"
            );
            let mut finished = store.load(&run_id).unwrap();
            finished.status = status;
            finished.finished_at = Some(Utc::now());
            store.update(&finished).unwrap();
            let finished = std::fs::read(store.run_json_path(&run_id)).unwrap();
            drop(lock_file);

            let status = status.as_str();
            let err = resume
                .await
                .unwrap()
                .expect_err("a finished run is never resumed");
            assert_eq!(
                err.to_string(),
                format!("run {run_id} already finished ({status}) — not resuming it")
            );
            assert!(!ship.exists(), "nothing ran on the {status} run");
            assert_eq!(
                std::fs::read(store.run_json_path(&run_id)).unwrap(),
                finished,
                "the {status} record is untouched"
            );
        }

        let tmp = tempfile::tempdir().unwrap();
        let (store, ship) = parked_gate_ship_run(tmp.path(), "run_not_late");
        store
            .request_resume_approval("run_not_late", "web", None, Utc::now(), None)
            .unwrap();
        resume_run("run_not_late", None, true, true, false)
            .await
            .expect("an unfinished run's decision is applied");
        assert_eq!(
            std::fs::read_to_string(&ship).unwrap(),
            "ran\n",
            "the approved path ran `ship`"
        );
        assert_eq!(
            store.load("run_not_late").unwrap().status,
            RunStatus::Completed
        );
        std::env::remove_var("RUPU_HOME");
    }

    /// `--if-unfinished` — how `cp serve`'s resume worker and gate sweep
    /// spawn `workflow resume` — serves a request made while the run was
    /// unfinished: a web resume of a pause, or gate decisions recorded on a
    /// waiting run. A run that finished before that spawned resume loaded it
    /// is refused, saying so, and nothing runs. Retrying a failed, rejected
    /// or cancelled run is an operator's call — the same command without
    /// the flag — and that still takes the run back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_requested_resume_never_retries_a_run_that_finished_since_the_request() {
        let _env = crate::test_support::ENV_LOCK.lock().await;
        crate::test_support::ensure_crypto_provider();
        for status in [
            RunStatus::Completed,
            RunStatus::Failed,
            RunStatus::Rejected,
            RunStatus::Cancelled,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let run_id = format!("run_requested_{}", status.as_str());
            let (store, ship) = parked_gate_ship_run(tmp.path(), &run_id);
            let mut rec = store.load(&run_id).unwrap();
            rec.status = status;
            rec.finished_at = Some(Utc::now());
            rec.awaiting.clear();
            rec.sync_awaiting_compat();
            store.update(&rec).unwrap();
            let finished = std::fs::read(store.run_json_path(&run_id)).unwrap();

            let err = resume_run(&run_id, None, true, true, false)
                .await
                .expect_err("a requested resume never retries a finished run");
            let status = status.as_str();
            assert!(
                err.to_string()
                    .starts_with(&format!("run {run_id} already finished ({status})")),
                "{err}"
            );
            assert!(!ship.exists(), "nothing ran on the {status} run");
            assert_eq!(
                std::fs::read(store.run_json_path(&run_id)).unwrap(),
                finished,
                "the {status} record is untouched"
            );

            if status != RunStatus::Completed.as_str() {
                resume_run(&run_id, None, true, false, false)
                    .await
                    .expect("the operator's retry takes the run back");
                let retried = store.load(&run_id).unwrap();
                assert_eq!(
                    (retried.status, retried.awaiting_step_id.as_deref()),
                    (RunStatus::AwaitingApproval, Some("gate")),
                    "the retried {status} run re-ran to its gate"
                );
            }
        }
        std::env::remove_var("RUPU_HOME");
    }

    // ── Task 5b-2a: CLI `--gate` wiring (approve/reject phase 1) ────────

    /// Record with TWO parked gates (`gate_a`, `gate_b`), neither overdue —
    /// the CLI-level counterpart to `runs.rs`'s `two_gate_record`, built
    /// straight off `sample_run_record` so it carries the same
    /// otherwise-valid `RunRecord` shape these CLI tests need.
    fn two_gate_awaiting_record(id: &str) -> RunRecord {
        let mut rec = sample_run_record(RunStatus::AwaitingApproval, None);
        rec.id = id.to_string();
        let since = Utc::now();
        rec.awaiting = vec![
            rupu_orchestrator::runs::AwaitingGate {
                step_id: "gate_a".into(),
                prompt: Some("approve a?".into()),
                since,
                expires_at: None,
            },
            rupu_orchestrator::runs::AwaitingGate {
                step_id: "gate_b".into(),
                prompt: Some("approve b?".into()),
                since,
                expires_at: None,
            },
        ];
        rec.sync_awaiting_compat();
        rec
    }

    const TWO_GATE_YAML: &str =
        "name: g\nsteps:\n  - id: gate_a\n    approval: {}\n  - id: gate_b\n    approval: {}\n";

    #[test]
    fn ambiguous_gate_message_lists_every_candidate_and_the_gate_flag() {
        let msg = ambiguous_gate_message(
            "approve",
            "run_x",
            &["gate_a".to_string(), "gate_b".to_string()],
        );
        assert!(msg.contains("gate_a"), "message: {msg}");
        assert!(msg.contains("gate_b"), "message: {msg}");
        assert!(msg.contains("--gate"), "message: {msg}");
        assert!(msg.contains("run_x"), "message: {msg}");
    }

    #[test]
    fn resolve_approve_gate_with_explicit_gate_targets_only_that_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = two_gate_awaiting_record("run_cli_approve_b");
        store.create(rec.clone(), TWO_GATE_YAML).unwrap();

        let outcome = resolve_approve_gate(&store, &rec.id, Some("gate_b"), None).unwrap();
        match outcome {
            ApproveGateOutcome::Approved { step_id, .. } => assert_eq!(step_id, "gate_b"),
            ApproveGateOutcome::ExpiredRejected { .. } => panic!("must not have expired"),
        }

        // gate_a is untouched and still parked; the run stays
        // AwaitingApproval (NOT Running — the set is non-empty).
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(reloaded.awaiting.len(), 1);
        assert_eq!(reloaded.awaiting[0].step_id, "gate_a");
    }

    #[test]
    fn resolve_approve_gate_with_no_gate_on_a_multi_gate_run_errors_listing_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = two_gate_awaiting_record("run_cli_approve_ambiguous");
        store.create(rec.clone(), TWO_GATE_YAML).unwrap();

        let err = resolve_approve_gate(&store, &rec.id, None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("gate_a"), "message: {msg}");
        assert!(msg.contains("gate_b"), "message: {msg}");
        assert!(msg.contains("--gate"), "message: {msg}");

        // Nothing mutated by the failed attempt.
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(reloaded.awaiting.len(), 2);
    }

    #[test]
    fn resolve_approve_gate_with_no_gate_on_a_single_gate_run_works_as_today() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = sample_run_record(RunStatus::AwaitingApproval, None);
        store
            .create(rec.clone(), "name: sample\nsteps: []\n")
            .unwrap();

        let outcome = resolve_approve_gate(&store, &rec.id, None, None).unwrap();
        match outcome {
            ApproveGateOutcome::Approved { step_id, .. } => assert_eq!(step_id, "step_approve"),
            ApproveGateOutcome::ExpiredRejected { .. } => panic!("must not have expired"),
        }
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
        assert!(reloaded.awaiting_step_id.is_none());
    }

    #[test]
    fn resolve_approve_gate_with_unknown_gate_id_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = two_gate_awaiting_record("run_cli_approve_unknown");
        store.create(rec.clone(), TWO_GATE_YAML).unwrap();

        let err = resolve_approve_gate(&store, &rec.id, Some("no_such_gate"), None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no_such_gate"), "message: {msg}");
        assert!(msg.contains("not awaiting approval"), "message: {msg}");
    }

    #[test]
    fn resolve_reject_gate_with_explicit_gate_targets_only_that_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = two_gate_awaiting_record("run_cli_reject_a");
        store.create(rec.clone(), TWO_GATE_YAML).unwrap();

        let outcome =
            resolve_reject_gate(&store, &rec.id, Some("no thanks"), Some("gate_a")).unwrap();
        assert_eq!(outcome.step_id, "gate_a");
        assert_eq!(outcome.via, "human");

        // gate_b is untouched and still parked; the run stays
        // AwaitingApproval (NOT Rejected — the set is non-empty).
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(reloaded.awaiting.len(), 1);
        assert_eq!(reloaded.awaiting[0].step_id, "gate_b");
    }

    #[test]
    fn resolve_reject_gate_with_no_gate_on_a_multi_gate_run_errors_listing_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = two_gate_awaiting_record("run_cli_reject_ambiguous");
        store.create(rec.clone(), TWO_GATE_YAML).unwrap();

        let err = resolve_reject_gate(&store, &rec.id, None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("gate_a"), "message: {msg}");
        assert!(msg.contains("gate_b"), "message: {msg}");
        assert!(msg.contains("--gate"), "message: {msg}");
    }

    #[test]
    fn resolve_reject_gate_with_no_gate_on_a_single_gate_run_works_as_today() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let rec = sample_run_record(RunStatus::AwaitingApproval, None);
        store
            .create(rec.clone(), "name: sample\nsteps: []\n")
            .unwrap();

        let outcome = resolve_reject_gate(&store, &rec.id, Some("no"), None).unwrap();
        assert_eq!(outcome.step_id, "step_approve");
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
    }

    // ── I-36 / I-38: gate decision provenance ─────────────────────────
    //
    // The gate audit record must always be written (even for an empty
    // `on_reject` chain), and must say WHO decided and WHETHER a human
    // decided at all. Full end-to-end tests, driving the real `reject`/
    // `approve` command handlers in-process (same code a spawned `rupu
    // workflow approve`/`reject` runs) against a real disk-backed
    // `RunStore` under a temp `RUPU_HOME`.

    /// Single-gate `AwaitingApproval` record with a real-on-disk workspace
    /// (required: the resume/cleanup rebuild path canonicalizes
    /// `workspace_path`). `expires_at` lets callers construct an overdue
    /// gate for the timeout-provenance test.
    fn single_gate_awaiting_record(
        id: &str,
        workspace: &std::path::Path,
        since: chrono::DateTime<Utc>,
        expires_at: Option<chrono::DateTime<Utc>>,
    ) -> RunRecord {
        let mut rec = sample_run_record(RunStatus::AwaitingApproval, None);
        rec.id = id.to_string();
        rec.workspace_path = workspace.to_path_buf();
        rec.transcript_dir = workspace.join(".rupu/transcripts");
        rec.awaiting = vec![rupu_orchestrator::runs::AwaitingGate {
            step_id: "gate".into(),
            prompt: Some("Approve?".into()),
            since,
            expires_at,
        }];
        rec.sync_awaiting_compat();
        rec
    }

    /// I-36: pre-fix, `reject()` only ran `run_reject_cleanup` (the sole
    /// `emit_gate_result` caller) when `cheap_on_reject_chain_len` reported
    /// a non-empty `on_reject:` chain — an empty chain (this fixture) short-
    /// circuited past it entirely, so NO gate decision row was ever written.
    #[tokio::test(flavor = "multi_thread")]
    async fn reject_with_empty_on_reject_chain_still_records_gate_decision_with_actor() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        crate::test_support::ensure_crypto_provider();

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let store = rupu_orchestrator::RunStore::new(home.join("runs"));
        let now = Utc::now();
        let rec = single_gate_awaiting_record("run_i36_empty_reject", &workspace, now, None);
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate\n    approval:\n      prompt: \"Approve?\"\n",
            )
            .unwrap();

        std::env::set_var("RUPU_HOME", &home);
        let result = reject(&rec.id, Some("not today"), None).await;
        std::env::remove_var("RUPU_HOME");
        result.expect("reject should succeed even with an empty on_reject chain");

        let step_results = store.read_step_results(&rec.id).unwrap();
        let gate_record = step_results.iter().find(|r| r.step_id == "gate").expect(
            "I-36: an empty on_reject chain must still record the gate's rejected decision",
        );
        let output: serde_json::Value = serde_json::from_str(&gate_record.output).unwrap();
        assert_eq!(output["decision"], "rejected");
        assert_eq!(output["reason"], "not today");
        assert_eq!(
            output["approver"],
            whoami::username(),
            "the rejecting operator's identity must be recorded, not discarded"
        );
    }

    /// I-38: the `cp serve` gate sweep resolves an overdue `on_timeout:
    /// approve` gate by spawning `rupu workflow approve --gate <id>` — the
    /// SAME code this test drives in-process. Pre-fix, `resolve_approve_gate`
    /// detected the overdue-timeout condition only to `println!` it, then
    /// still resumed via the plain approve-resume path, which hardcoded
    /// `via: "human"` — indistinguishable from a genuine operator decision.
    #[tokio::test(flavor = "multi_thread")]
    async fn approve_of_an_overdue_on_timeout_approve_gate_records_via_timeout() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        crate::test_support::ensure_crypto_provider();

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let store = rupu_orchestrator::RunStore::new(home.join("runs"));
        let now = Utc::now();
        let since = now - chrono::Duration::seconds(120);
        let overdue = now - chrono::Duration::seconds(30);
        let rec = single_gate_awaiting_record("run_i38_overdue", &workspace, since, Some(overdue));
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate\n    approval:\n      prompt: \"Approve?\"\n      timeout_seconds: 10\n      on_timeout: approve\n",
            )
            .unwrap();

        std::env::set_var("RUPU_HOME", &home);
        let result = approve(&rec.id, None, None, None).await;
        std::env::remove_var("RUPU_HOME");
        result.expect("approve of an overdue on_timeout: approve gate should succeed");

        let step_results = store.read_step_results(&rec.id).unwrap();
        let gate_record = step_results
            .iter()
            .find(|r| r.step_id == "gate")
            .expect("gate decision must be recorded");
        let output: serde_json::Value = serde_json::from_str(&gate_record.output).unwrap();
        assert_eq!(output["decision"], "approved");
        assert_eq!(
            output["via"], "timeout",
            "a sweep/timeout-driven approve must not be indistinguishable from a human one"
        );
    }

    /// I-38 guard: a genuine, NOT-overdue operator approve must still record
    /// `via: "human"` and the operator's own identity — proves the timeout
    /// detection above doesn't over-apply to the ordinary case.
    #[tokio::test(flavor = "multi_thread")]
    async fn approve_of_a_fresh_gate_still_records_via_human_and_operator_identity() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        crate::test_support::ensure_crypto_provider();

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let store = rupu_orchestrator::RunStore::new(home.join("runs"));
        let now = Utc::now();
        let rec = single_gate_awaiting_record("run_i38_fresh", &workspace, now, None);
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate\n    approval:\n      prompt: \"Approve?\"\n",
            )
            .unwrap();

        std::env::set_var("RUPU_HOME", &home);
        let result = approve(&rec.id, None, None, None).await;
        std::env::remove_var("RUPU_HOME");
        result.expect("approve of a fresh gate should succeed");

        let step_results = store.read_step_results(&rec.id).unwrap();
        let gate_record = step_results
            .iter()
            .find(|r| r.step_id == "gate")
            .expect("gate decision must be recorded");
        let output: serde_json::Value = serde_json::from_str(&gate_record.output).unwrap();
        assert_eq!(output["decision"], "approved");
        assert_eq!(output["via"], "human");
        assert_eq!(output["approver"], whoami::username());
    }

    /// ISSUES.md I-82: a web-initiated approve's true actor must reach the
    /// gate decision row, not a placeholder or the OS user running `cp
    /// serve`. Drives the exact same two-step handoff the real system
    /// does across its process boundary:
    ///   1. `request_resume_approval(..., "web", ...)` — what the CP web
    ///      `approve_run` handler calls; it records the approval with its
    ///      actor (spec §7) and the resume marker (`resume_approver` too).
    ///   2. `resume_run` — what `cp serve`'s resume worker spawns as `rupu
    ///      workflow resume <id>` for a run with recorded decisions
    ///      (`resume_subcommand`); its runner writes the gate's row from
    ///      the recorded decision, actor included.
    /// Before the actor travelled with the decision, the worker's child
    /// fell back to `whoami::username()`, so the recorded `approver` was
    /// never `"web"` — it was whatever account ran the worker process.
    #[tokio::test(flavor = "multi_thread")]
    async fn approve_via_web_path_records_web_actor_not_operator_identity() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        crate::test_support::ensure_crypto_provider();

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let store = rupu_orchestrator::RunStore::new(home.join("runs"));
        let now = Utc::now();
        let rec = single_gate_awaiting_record("run_i82_web_approve", &workspace, now, None);
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate\n    approval:\n      prompt: \"Approve?\"\n",
            )
            .unwrap();

        // Step 1: the CP web handler's approve.
        store
            .request_resume_approval(&rec.id, "web", None, Utc::now(), None)
            .expect("web approve should be recorded");
        let recorded = store.load(&rec.id).unwrap();
        assert_eq!(
            recorded.resume_approver.as_deref(),
            Some("web"),
            "the resolved actor must be persisted onto the resume marker"
        );
        assert_eq!(
            recorded
                .pending_decision("gate")
                .and_then(|d| d.approver.as_deref()),
            Some("web"),
            "the recorded decision carries its actor"
        );

        // Step 2: the resume worker's spawned `workflow resume`, simulated
        // in-process (see `resume_one_run`'s own test for the argv half).
        std::env::set_var("RUPU_HOME", &home);
        let result = resume_run(&rec.id, None, true, false, false).await;
        std::env::remove_var("RUPU_HOME");
        result.expect("the web-approved run resumes");

        let step_results = store.read_step_results(&rec.id).unwrap();
        let gate_record = step_results
            .iter()
            .find(|r| r.step_id == "gate")
            .expect("gate decision must be recorded");
        let output: serde_json::Value = serde_json::from_str(&gate_record.output).unwrap();
        assert_eq!(output["decision"], "approved");
        assert_eq!(
            output["approver"], "web",
            "gate decision must name the web approver, not a placeholder or \
             the OS user running the resume worker (got {:?})",
            output["approver"]
        );
        assert_ne!(
            output["approver"],
            serde_json::json!(whoami::username()),
            "must not silently fall back to the OS user's identity"
        );
    }

    // ── I-41: gate/action arms in the steps table ────────────────────
    //
    // Before this, both fell through to the `linear` arm, printing
    // KIND=linear with a BLANK primary column — a gate has no `agent:`,
    // and an action step's whole identity is the tool it calls, which was
    // never named anywhere in the table. The graph renderer already
    // handled both; this table was the only view that didn't.

    fn parse_one_step(yaml: &str) -> rupu_orchestrator::Step {
        let wf = rupu_orchestrator::Workflow::parse(yaml).expect("fixture must parse");
        wf.steps.into_iter().next().expect("one step")
    }

    #[test]
    fn steps_table_renders_a_gate_node_as_kind_gate_not_linear() {
        let step = parse_one_step(
            r#"
name: gated
steps:
  - id: sign-off
    approval:
      required: true
      prompt: "Ship this to production?"
      timeout_seconds: 3600
      on_timeout: reject
"#,
        );
        let (kind, primary, detail) = workflow_step_table_summary(&step);
        assert_eq!(kind, "gate", "a gate must not render as `linear`");
        assert!(
            primary.contains("Ship this"),
            "the gate prompt belongs in PRIMARY, which was blank before: {primary}"
        );
        assert!(detail.contains("timeout 3600s"), "detail was: {detail}");
        assert!(detail.contains("on_timeout reject"), "detail was: {detail}");
    }

    #[test]
    fn steps_table_renders_an_action_node_naming_the_tool() {
        let step = parse_one_step(
            r#"
name: acts
steps:
  - id: comment
    action: issues.comment
    with:
      project: "acme/widget"
      number: 7
      body: "triaged"
"#,
        );
        let (kind, primary, detail) = workflow_step_table_summary(&step);
        assert_eq!(kind, "action", "an action must not render as `linear`");
        assert_eq!(
            primary, "issues.comment",
            "the tool name is the action's identity and was never shown before"
        );
        // `with:` keys are listed sorted so the column is stable across runs.
        assert!(
            detail.contains("with body, number, project"),
            "detail was: {detail}"
        );
    }

    #[test]
    fn steps_table_still_renders_a_plain_agent_step_as_linear() {
        // Guard against the new arms swallowing ordinary steps: an agent step
        // that merely *carries* an inline `approval:` is NOT a gate node.
        let step = parse_one_step(
            r#"
name: plain
steps:
  - id: build
    agent: coder
    prompt: "do the thing"
    approval:
      required: true
"#,
        );
        let (kind, primary, _detail) = workflow_step_table_summary(&step);
        assert_eq!(kind, "linear");
        assert_eq!(primary, "coder");
    }

    // ── I-78: `ask` is effectively `bypass` for workflow steps ───────
    //
    // Operator decision (2026-07-28): keep the behavior, make it visible.
    // Tightening `ask` would break every workflow that writes without an
    // explicit --mode, because `ask` is ALSO the default.

    #[test]
    fn omitting_mode_warns_that_steps_run_at_bypass() {
        // The warning must fire only when the operator made no choice.
        assert!(should_warn_ask_is_bypass(None, "ask"));
    }

    #[test]
    fn an_explicit_mode_never_warns() {
        // Someone who typed --mode has decided; nagging them is noise.
        assert!(!should_warn_ask_is_bypass(Some("ask"), "ask"));
        assert!(!should_warn_ask_is_bypass(Some("bypass"), "bypass"));
        assert!(!should_warn_ask_is_bypass(Some("readonly"), "readonly"));
    }

    #[test]
    fn a_resolved_non_ask_mode_never_warns() {
        // Defensive: if the default ever stops being `ask`, this must not
        // start warning about a mode that does gate writes.
        assert!(!should_warn_ask_is_bypass(None, "readonly"));
    }

    // ── Task 6: run-id fragment resolution ────────────────────────────

    fn run_candidates() -> Vec<RunCandidate> {
        let now = chrono::Utc::now();
        vec![
            RunCandidate {
                id: "run_01KYSMDNG84N9Z8XXHQZP3GKYJ".to_string(),
                workflow_name: "nightly-health".to_string(),
                crew: String::new(),
                status: rupu_orchestrator::RunStatus::Completed,
                started_at: now,
            },
            RunCandidate {
                id: "run_01KYSM3KE60KM2P2EDJR1V1BCP".to_string(),
                workflow_name: "pr-code-review".to_string(),
                crew: String::new(),
                status: rupu_orchestrator::RunStatus::Failed,
                started_at: now,
            },
            RunCandidate {
                id: "run_01KYPASX18NYRER5NQPDWB2HZV".to_string(),
                workflow_name: "issue-triage".to_string(),
                crew: String::new(),
                status: rupu_orchestrator::RunStatus::Running,
                started_at: now,
            },
        ]
    }

    #[test]
    fn resolve_run_id_accepts_a_crew_codename() {
        let mut c = run_candidates();
        c[0].crew = "jade-reef".into();
        assert_eq!(resolve_run_id(&c, "jade-reef").expect("resolves"), c[0].id);
        assert!(resolve_run_id(&c, "amber-lake").is_err());
    }

    #[test]
    fn resolve_run_id_accepts_compact_form() {
        let c = run_candidates();
        let compact = crate::output::ids::compact_id(&c[0].id);
        assert_eq!(compact, "run_01KYSMDN…GKYJ");
        assert_eq!(resolve_run_id(&c, &compact).expect("resolves"), c[0].id);
    }

    #[test]
    fn resolve_run_id_accepts_bare_suffix() {
        let c = run_candidates();
        assert_eq!(resolve_run_id(&c, "P3GKYJ").expect("resolves"), c[0].id);
    }

    #[test]
    fn resolve_run_id_accepts_full_id() {
        let c = run_candidates();
        assert_eq!(resolve_run_id(&c, &c[2].id).expect("resolves"), c[2].id);
    }

    #[test]
    fn resolve_run_id_errors_on_ambiguity_listing_candidates() {
        // ULIDs from the same era share a long prefix — the common case.
        let c = run_candidates();
        let err = resolve_run_id(&c, "run_01KYSM").expect_err("ambiguous");
        let msg = err.to_string();
        assert!(msg.contains("ambiguous"), "got: {msg}");
        assert!(msg.contains(&c[0].id), "got: {msg}");
        assert!(msg.contains(&c[1].id), "got: {msg}");
        // The non-matching run must not be listed.
        assert!(!msg.contains(&c[2].id), "got: {msg}");
    }

    #[test]
    fn resolve_run_id_ambiguity_message_includes_disambiguating_context() {
        // Finding 3: bare ids alone are indistinguishable ULIDs. The
        // ambiguity error must carry workflow name and status per
        // candidate — the data is already in hand from the records
        // used to detect the ambiguity, so this costs no extra I/O.
        let c = run_candidates();
        let err = resolve_run_id(&c, "run_01KYSM").expect_err("ambiguous");
        let msg = err.to_string();
        assert!(msg.contains(&c[0].workflow_name), "got: {msg}");
        assert!(msg.contains(&c[1].workflow_name), "got: {msg}");
        assert!(msg.contains(c[0].status.as_str()), "got: {msg}");
        assert!(msg.contains(c[1].status.as_str()), "got: {msg}");
    }

    #[test]
    fn resolve_run_id_reports_unknown() {
        let err = resolve_run_id(&run_candidates(), "zzzzzz").expect_err("unknown");
        assert!(err.to_string().contains("unknown run"));
    }

    fn runs_row_for_test(
        run_id: &str,
        status: &str,
        started_at: &str,
        expires_in_seconds: Option<i64>,
    ) -> WorkflowRunsRow {
        WorkflowRunsRow {
            run_id: run_id.to_string(),
            codename: "cobalt-harbor".to_string(),
            status: status.to_string(),
            started_at: started_at.to_string(),
            duration_seconds: Some(194),
            expires_in_seconds,
            total_tokens: 1_820_000,
            cost_usd: Some(5.522),
            workflow: "nightly-maintainability-security".to_string(),
        }
    }

    fn runs_test_now() -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        chrono::Utc.with_ymd_and_hms(2026, 7, 30, 17, 0, 0).unwrap()
    }

    fn runs_test_prefs() -> crate::cmd::ui::UiPrefs {
        let cfg = rupu_config::UiConfig::default();
        crate::cmd::ui::UiPrefs::resolve(&cfg, true, None, None, None)
    }

    #[test]
    fn workflow_runs_table_compacts_glyphs_and_drops_empty_expires() {
        let rows = vec![
            runs_row_for_test(
                "run_01KYSMDNG84N9Z8XXHQZP3GKYJ",
                "completed",
                "2026-07-30T13:46:31+00:00",
                None,
            ),
            runs_row_for_test(
                "run_01KYPASX18NYRER5NQPDWB2HZV",
                "failed",
                "2026-07-29T07:00:43+00:00",
                None,
            ),
        ];
        let out = render_workflow_runs_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );

        assert!(out.contains("run_01KYSMDN…GKYJ"), "got: {out}");
        assert!(
            !out.contains("run_01KYSMDNG84N9Z8XXHQZP3GKYJ"),
            "full id leaked into a cell: {out}"
        );
        assert!(out.contains("✓ completed"), "got: {out}");
        assert!(out.contains("✗ failed"), "got: {out}");
        assert!(out.contains("3h ago"), "relative start missing: {out}");
        assert!(!out.contains("EXPIRES"), "empty EXPIRES survived: {out}");
        assert!(out.contains("2 runs"), "summary missing: {out}");
    }

    #[test]
    fn workflow_runs_keeps_expires_when_a_run_has_one() {
        // Suppression must be driven by the data, not hardcoded.
        let rows = vec![
            runs_row_for_test(
                "run_a1b2c3d4e5f6g7h8i9j0k1l2",
                "running",
                "2026-07-30T16:00:00+00:00",
                Some(300),
            ),
            runs_row_for_test(
                "run_z9y8x7w6v5u4t3s2r1q0p9o8",
                "completed",
                "2026-07-30T15:00:00+00:00",
                None,
            ),
        ];
        let out = render_workflow_runs_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );
        assert!(out.contains("EXPIRES"), "populated EXPIRES dropped: {out}");
    }

    #[test]
    fn workflow_runs_survives_an_unparseable_started_at() {
        let rows = vec![runs_row_for_test(
            "run_01KYSMDNG84N9Z8XXHQZP3GKYJ",
            "completed",
            "not-a-timestamp",
            None,
        )];
        let out = render_workflow_runs_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );
        assert!(out.contains("not-a-timestamp"), "row was dropped: {out}");
    }

    #[test]
    fn workflow_runs_parses_the_real_stored_started_at_format() {
        // `WorkflowRunsRow.started_at` is written (see `runs()`) as
        // `run.started_at.format("%Y-%m-%d %H:%M:%S")` — not RFC3339.
        // The real format must recover the instant and render a
        // relative age, not fall through to the literal-text branch.
        let rows = vec![runs_row_for_test(
            "run_01KYSMDNG84N9Z8XXHQZP3GKYJ",
            "completed",
            "2026-07-30 13:00:00",
            None,
        )];
        let out = render_workflow_runs_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );
        assert!(out.contains("4h ago"), "got: {out}");
        assert!(
            !out.contains("2026-07-30 13:00:00"),
            "literal text leaked instead of a relative age: {out}"
        );
    }

    #[test]
    fn workflow_runs_stored_format_renders_iso_under_absolute() {
        let rows = vec![runs_row_for_test(
            "run_01KYSMDNG84N9Z8XXHQZP3GKYJ",
            "completed",
            "2026-07-30 13:00:00",
            None,
        )];
        let out = render_workflow_runs_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts {
                absolute: true,
                all_columns: false,
            },
            runs_test_now(),
        );
        assert!(out.contains("2026-07-30T13:00:00"), "got: {out}");
    }

    #[test]
    fn workflow_runs_in_flight_duration_shows_the_pre_task_label() {
        // A run with no `finished_at` yet (running / awaiting) must keep
        // the explicit "(in flight)" label from the pre-task
        // `render_table`, not an em dash from `CellValue::Missing`.
        let mut row = runs_row_for_test(
            "run_01KYSMDNG84N9Z8XXHQZP3GKYJ",
            "running",
            "2026-07-30T13:00:00+00:00",
            None,
        );
        row.duration_seconds = None;
        let out = render_workflow_runs_table(
            &[row],
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );
        assert!(out.contains("(in flight)"), "got: {out}");
    }

    #[test]
    fn workflow_runs_duration_column_survives_when_every_row_is_in_flight() {
        // The regression this guards against: mapping an unfinished
        // run's duration to `CellValue::Missing` makes DURATION eligible
        // for empty-column suppression, so a listing where every
        // displayed row is still running (e.g. `--status running`) would
        // drop the column outright.
        let mut a = runs_row_for_test(
            "run_a1b2c3d4e5f6g7h8i9j0k1l2",
            "running",
            "2026-07-30T16:00:00+00:00",
            None,
        );
        a.duration_seconds = None;
        let mut b = runs_row_for_test(
            "run_z9y8x7w6v5u4t3s2r1q0p9o8",
            "running",
            "2026-07-30T15:00:00+00:00",
            None,
        );
        b.duration_seconds = None;
        let out = render_workflow_runs_table(
            &[a, b],
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );
        assert!(out.contains("DURATION"), "column was suppressed: {out}");
        assert!(out.contains("(in flight)"), "got: {out}");
    }

    #[test]
    fn workflow_runs_cost_column_survives_when_every_row_is_not_computable() {
        // I-2 regression guard, same class as the DURATION bug above:
        // `cost_usd: None` means *not computable* (no usage rows, or no
        // `[pricing]` configured) — not "this run has no cost dimension".
        // Mapping it to `CellValue::Missing` makes COST eligible for
        // empty-column suppression, so a user with no `[pricing]`
        // configured at all would lose the column on every invocation of
        // `workflow runs`, not just a filtered subset.
        let mut a = runs_row_for_test(
            "run_a1b2c3d4e5f6g7h8i9j0k1l2",
            "failed",
            "2026-07-30T16:00:00+00:00",
            None,
        );
        a.cost_usd = None;
        let mut b = runs_row_for_test(
            "run_z9y8x7w6v5u4t3s2r1q0p9o8",
            "failed",
            "2026-07-30T15:00:00+00:00",
            None,
        );
        b.cost_usd = None;
        let out = render_workflow_runs_table(
            &[a, b],
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );
        assert!(out.contains("COST"), "column was suppressed: {out}");
        assert!(out.contains("n/a"), "got: {out}");
    }

    #[test]
    fn workflow_runs_finished_duration_is_unchanged() {
        let rows = vec![runs_row_for_test(
            "run_01KYSMDNG84N9Z8XXHQZP3GKYJ",
            "completed",
            "2026-07-30T13:00:00+00:00",
            None,
        )];
        let out = render_workflow_runs_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            runs_test_now(),
        );
        assert!(out.contains("194s"), "got: {out}");
    }

    fn run_for_test(
        id: &str,
        workflow_name: &str,
        status: rupu_orchestrator::RunStatus,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> LatestRun {
        LatestRun {
            workflow_name: workflow_name.to_string(),
            status: format!("{status:?}").to_lowercase(),
            started_at,
            run_id: id.to_string(),
        }
    }

    #[test]
    fn latest_run_keeps_only_the_most_recent_per_workflow() {
        use chrono::TimeZone;
        let older = chrono::Utc.with_ymd_and_hms(2026, 7, 28, 9, 0, 0).unwrap();
        let newer = chrono::Utc.with_ymd_and_hms(2026, 7, 30, 9, 0, 0).unwrap();
        let runs = vec![
            run_for_test(
                "run_old",
                "nightly",
                rupu_orchestrator::RunStatus::Failed,
                older,
            ),
            run_for_test(
                "run_new",
                "nightly",
                rupu_orchestrator::RunStatus::Completed,
                newer,
            ),
            run_for_test(
                "run_other",
                "review",
                rupu_orchestrator::RunStatus::Completed,
                older,
            ),
        ];
        let map = latest_run_by_workflow(&runs);
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("nightly").unwrap().run_id, "run_new");
        assert_eq!(map.get("review").unwrap().run_id, "run_other");
    }

    #[test]
    fn latest_run_on_an_empty_list_is_empty() {
        assert!(latest_run_by_workflow(&[]).is_empty());
    }

    #[test]
    fn workflow_list_table_shows_steps_last_run_and_schedule() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 7, 30, 17, 0, 0).unwrap();
        let ran = chrono::Utc.with_ymd_and_hms(2026, 7, 30, 13, 0, 0).unwrap();
        let rows = vec![
            WorkflowListDisplayRow {
                name: "nightly-health".to_string(),
                scope: "project".to_string(),
                steps: Some(7),
                schedule: Some("0 7 * * *".to_string()),
                last_run: Some(("completed".to_string(), ran)),
            },
            WorkflowListDisplayRow {
                name: "action-demo".to_string(),
                scope: "project".to_string(),
                steps: Some(2),
                schedule: None,
                last_run: None,
            },
        ];
        let out = render_workflow_list_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            now,
        );

        assert!(out.contains("STEPS"), "got: {out}");
        assert!(out.contains("LAST RUN"), "got: {out}");
        assert!(out.contains("SCHEDULE"), "got: {out}");
        assert!(out.contains("✓ completed"), "got: {out}");
        assert!(out.contains("4h ago"), "got: {out}");
        assert!(out.contains("0 7 * * *"), "got: {out}");
        assert!(out.contains("2 workflows"), "summary missing: {out}");
    }

    #[test]
    fn workflow_list_renders_an_unparseable_workflow_as_a_row() {
        // One malformed file must not blank the listing.
        let now = chrono::Utc::now();
        let rows = vec![WorkflowListDisplayRow {
            name: "broken".to_string(),
            scope: "project".to_string(),
            steps: None,
            schedule: None,
            last_run: None,
        }];
        let out = render_workflow_list_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            now,
        );
        assert!(out.contains("broken"), "row was dropped: {out}");
    }

    #[test]
    fn workflow_list_name_never_wraps_under_narrow_squeeze() {
        // I-1 regression guard: a workflow name is an identifier the CLI
        // accepts back (`workflow show`/`run`/`runs --workflow`). Going
        // from 2 columns to 5 (this task) squeezed NAME below the
        // longest real name at a normal 80-column terminal, splitting
        // e.g. "nightly-maintainability-security" across two lines —
        // and a wrapped name does not resolve. Force real squeeze
        // pressure the same way `entity_table`'s own no-wrap tests do,
        // via the shared `render_at_width` test hook, since production
        // `render_workflow_list_table` only exposes real-terminal-width
        // rendering.
        let now = chrono::Utc::now();
        let longest = "nightly-maintainability-security";
        let rows = vec![WorkflowListDisplayRow {
            name: longest.to_string(),
            scope: "project".to_string(),
            steps: Some(3),
            schedule: Some("0 7 * * *".to_string()),
            last_run: Some(("completed".to_string(), now - chrono::Duration::hours(9))),
        }];
        let out = build_workflow_list_table(
            &rows,
            &runs_test_prefs(),
            crate::output::entity_table::RenderOpts::default(),
            now,
        )
        .render_at_width(now, 80);
        assert!(
            out.contains(longest),
            "longest workflow name must render intact on one line: {out}"
        );
    }

    #[test]
    fn summary_enabled_truth_table() {
        // (attach_ui, has_shared_printer) -> prints the completion summary
        assert!(
            super::summary_enabled(true, false),
            "interactive run prints"
        );
        assert!(
            !super::summary_enabled(true, true),
            "shared-printer (autoflow) run must not print a per-run block"
        );
        assert!(
            !super::summary_enabled(false, false),
            "no-UI run (cron/webhook/run_by_*) prints nothing"
        );
        assert!(!super::summary_enabled(false, true));
    }

    #[test]
    fn attach_opts_default_keeps_terse_done_line() {
        // `rupu watch` (and any caller using `..AttachOpts::default()`) must
        // keep the terse `✓ … complete` line; only `execute_workflow_invocation`
        // opts in to suppressing it when the shared summary follows.
        assert!(!crate::output::workflow_printer::AttachOpts::default().suppress_done_line);
    }
}

//! `rupu agentiflow run <def>` — launch an agentiflow in the foreground (or,
//! with `--detach`, in a background process of its own) — plus `list` /
//! `status <id>`, which read the runs it leaves under `<global>/agentiflows/`,
//! and `send` / `stop`, the operator's controls over a run that is in flight.
//!
//! Wires together: paths → layered config → definition loader → engagement
//! profiles (fail-closed `validate`) → lead agent → provider config → the two
//! provider closures → `rupu_agentiflow::run_agentiflow`. The envelope, lead
//! driver and fleet live in `rupu-agentiflow`; this module only assembles
//! their inputs from the same machinery `rupu run` uses.
//!
//! # The two provider closures
//!
//! `run_agentiflow` takes providers as closures, not instances (a provider is
//! consumed by each run and is not `Clone`). The two call sites are in
//! different contexts, so the closures are built differently:
//!
//! - **`make_provider`** (the lead, one provider per round) is called on
//!   `run_agentiflow`'s plain worker thread, outside any runtime, so it owns a
//!   dedicated runtime and `block_on`s the EXISTING async
//!   `build_for_provider_with_config` each round. That gives the lead every
//!   auth mode, including Anthropic OAuth, and a per-round credential refresh.
//!   It is pre-validated once at launch so a config/auth error is a launch
//!   error rather than a panic in round one.
//! - **`generation.factory`** (a provider for each `generate_workflow` call) is
//!   invoked INSIDE the lead driver's current-thread runtime, where `block_on`
//!   and `block_in_place` both panic, so it must be synchronous. It builds from
//!   a credential resolved once at launch through the sync
//!   `build_provider_from_credential`. Anthropic OAuth cannot be built
//!   synchronously (its session bootstrap awaits the network), so under that
//!   credential generation is left OFF (`generation: None`, a warning), not
//!   faked.

use crate::output::formats::{self, OutputFormat};
use crate::output::report::{self as output_report, CollectionOutput, DetailOutput};
use crate::paths;
use anyhow::{anyhow, Context};
use chrono::{DateTime, Utc};
use clap::Subcommand;
use rupu_agentiflow::{
    agentiflow_dir, hard_stop, locate_agentiflow_def, new_run_id, run_agentiflow, AgentiflowDef,
    AgentiflowRecord, Budget, CoverageTarget, EnvelopeOutcome, GenerationCapability, GoalTarget,
    HardStopOutcome, LeadInputs, LeadProvider, OperatorQueue, ReapSummary, RunAgentiflowOpts,
};
use rupu_auth::CredentialResolver;
use rupu_runtime::argv::{AgentiflowRun, RunArgv};
use rupu_runtime::provider_factory;
use rupu_runtime::spawn::{SpawnSpec, SpawnStdio};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

#[derive(Subcommand, Debug)]
pub enum Action {
    /// Run an agentiflow in the foreground until its envelope stops it.
    ///
    /// Loads `<project>/.rupu/agentiflows/<DEF>.yaml` (else
    /// `~/.rupu/agentiflows/<DEF>.yaml`), validates it against its engagement
    /// profiles, and runs it to a stop: goals met, coverage reached, a budget
    /// or ceiling, or an operator stop. Prints the run id up front (stderr) and
    /// the outcome at the end.
    ///
    /// With `--detach` the run goes to a background process of its own and the
    /// command returns as soon as the run has started, printing the run id on
    /// stdout; follow it with `agentiflow status <id>`, steer it with `send`,
    /// end it with `stop`. A run that cannot start (no credential, an invalid
    /// definition) is reported here with the cause, not left to fail unseen.
    Run {
        /// Agentiflow name (matches an `agentiflows/<name>.yaml` file).
        def: String,
        /// Run in the background: start the run in its own process group and
        /// return once it has started. The background process's stderr is kept
        /// in `<run dir>/detach.log`; a run that fails before it starts has
        /// that error printed here and no run directory left behind.
        #[arg(long)]
        detach: bool,
        /// Internal: the run id a detached parent minted for this process, so
        /// the id it printed is the run this process records.
        #[arg(long, hide = true, value_name = "ID", conflicts_with = "detach")]
        run_id: Option<String>,
        /// Internal: pin the definition to configured RUPU_HOME without
        /// changing the run's working directory or other configuration layers.
        #[arg(long, hide = true)]
        global_definition_only: bool,
    },
    /// List agentiflow runs, newest first.
    ///
    /// Reads `<RUPU_HOME>/agentiflows/af_*/agentiflow.json`. The definition
    /// files that sit beside the run directories are not runs and are not
    /// listed (see `rupu agent list` / `rupu workflow list` for definitions).
    List,
    /// Show one agentiflow run: goals, budget, rounds and why it stopped.
    Status {
        /// Run id (`af_...`): the full id, the compact form `list` prints, or
        /// a unique prefix / suffix of it.
        id: String,
    },
    /// Send a message to a running agentiflow's lead, as its operator.
    ///
    /// The message goes into the run's message space and the lead receives it
    /// before its next model call, mid-round included; the next round's
    /// prompt recaps it. `--now` marks it urgent: it is put first, and the
    /// lead's current round ends early so the lead turns to it. A run that
    /// isn't running (finished, or its coordinator died) takes no message.
    Send {
        /// Run id (`af_...`): the full id, the compact form `list` prints, or
        /// a unique prefix / suffix of it.
        id: String,
        /// What to tell the lead.
        message: String,
        /// Mark the message urgent and end the lead's current round early.
        #[arg(long)]
        now: bool,
    },
    /// Stop a running agentiflow.
    ///
    /// By default the stop is graceful: it is queued for the envelope, which winds the run down at the next round boundary (the
    /// units it launched are stopped with it). `--now` is the hard stop: it
    /// SIGTERMs the coordinator (and, for a detached run, the process group it
    /// leads, so what its lead's tools started goes too), SIGTERMs every unit
    /// still running (SIGKILL for one that outlives a short grace), then
    /// records the run as failed (`operator_stop:now`) without waiting for the
    /// round.
    Stop {
        /// Run id (`af_...`): the full id, the compact form `list` prints, or
        /// a unique prefix / suffix of it.
        id: String,
        /// Hard stop: signal the coordinator and its units now.
        #[arg(long)]
        now: bool,
    },
    /// Watch an agentiflow run: its event log and its lead's current round.
    ///
    /// Prints the run's `events.jsonl` (everything so far, then each line as it
    /// lands) and the lead's transcript for the round in progress, moving on to
    /// the next round's transcript as it starts. By default it follows the run
    /// until it ends (a goal met, a budget, a stop, a failure) and then prints
    /// why it stopped. `--no-follow` (`--once`) prints what the run has
    /// recorded so far and returns. Attaching to a run that already finished
    /// shows its log and returns at once. Ctrl-C leaves the run going.
    Attach {
        /// Run id (`af_...`): the full id, the compact form `list` prints, or
        /// a unique prefix / suffix of it.
        id: String,
        /// Print what the run has recorded so far and return, instead of
        /// following it until it ends.
        #[arg(long = "no-follow", visible_alias = "once", action = clap::ArgAction::SetFalse)]
        follow: bool,
    },
    /// Supervise agentiflow runs: reap the ones whose coordinator died.
    ///
    /// A coordinator that is killed (SIGKILL, a crash, the machine going down)
    /// leaves its run `running` forever and its detached units burning tokens.
    /// This runs a sweep at startup and then every `[agentiflow]
    /// serve_interval_secs` (default 60), recording each such run as failed
    /// (`orphaned: coordinator pid <p> not running`) and stopping its units. It
    /// runs until SIGTERM / Ctrl-C. `rupu cp serve` runs the same sweep on its
    /// own tick, so this is for hosts that do not run the control plane.
    /// `[agentiflow] serve_enabled = false` or `reaper_enabled = false` turns
    /// it off.
    Serve,
}

pub async fn handle(
    action: Action,
    global_format: Option<OutputFormat>,
    absolute: bool,
    all_columns: bool,
) -> ExitCode {
    let result = match action {
        Action::Run {
            def,
            detach,
            run_id,
            global_definition_only,
        } => run_cmd(&def, detach, run_id, global_definition_only, global_format).await,
        Action::List => list_cmd(global_format, absolute, all_columns),
        Action::Status { id } => status_cmd(&id, global_format),
        Action::Send { id, message, now } => send_cmd(&id, &message, now),
        Action::Stop { id, now } => stop_cmd(&id, now).await,
        Action::Attach { id, follow } => attach_cmd(&id, follow).await,
        Action::Serve => serve_cmd().await,
    };
    match result {
        Ok(()) => ExitCode::from(0),
        // `{:#}` keeps the cause chain ("build the lead's provider: missing credential ...").
        Err(e) => crate::output::diag::fail(format!("{e:#}")),
    }
}

pub fn ensure_output_format(action: &Action, format: OutputFormat) -> anyhow::Result<()> {
    let (command_name, supported) = match action {
        Action::Run { .. } => ("agentiflow run", output_report::TABLE_JSON),
        Action::List => ("agentiflow list", output_report::TABLE_JSON_CSV),
        Action::Status { .. } => ("agentiflow status", output_report::TABLE_JSON),
        Action::Send { .. } => ("agentiflow send", output_report::TABLE_ONLY),
        Action::Stop { .. } => ("agentiflow stop", output_report::TABLE_ONLY),
        Action::Attach { .. } => ("agentiflow attach", output_report::TABLE_ONLY),
        Action::Serve => ("agentiflow serve", output_report::TABLE_ONLY),
    };
    formats::ensure_supported(command_name, format, supported)
}

async fn run_cmd(
    def_name: &str,
    detach: bool,
    run_id: Option<String>,
    global_definition_only: bool,
    format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    paths::ensure_dir(&global)?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    // Both the definition loader and the agent loader take the parent of
    // `agentiflows/` / `agents/`, which in a project is `<root>/.rupu`.
    let project_rupu = project_root.as_ref().map(|p| p.join(".rupu"));

    // Layered config (global → customer → project), failing on a malformed
    // file or a dangling customer as `rupu run` does. The run records the
    // customer it resolved.
    let cfg_paths = paths::config_paths(&global, project_root.as_deref(), &pwd)?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;

    // ---- the definition, validated before anything is built -----------------
    let (_, def) = locate_run_definition(
        &global,
        project_rupu.as_deref(),
        def_name,
        global_definition_only,
    )?;
    // The same overlay-aware registry every other entry point resolves
    // engagement profiles through (`findings_opts::resolve_engagement`):
    // built-ins, then `<global>/profiles`, then `<workspace>/.rupu/profiles`.
    let active = def.check(&global, Some(&pwd))?;

    // ---- the lead agent -------------------------------------------------------
    let spec = rupu_agent::load_agent(&global, project_rupu.as_deref(), &def.lead)
        .with_context(|| format!("load lead agent `{}`", def.lead))?;

    // Pre-flight, before any credential lookup (and before `--detach`), so a
    // typo'd provider name fails with a config error rather than a confusing
    // auth one. The provider itself is resolved and built by the run's
    // assembler, exactly as for `rupu run`.
    let provider_name = provider_factory::resolve_provider_name(
        spec.provider.as_deref(),
        cfg.default_provider.as_deref(),
    );
    if !provider_factory::is_dispatchable_provider(&provider_name, &cfg.providers) {
        anyhow::bail!(
            "provider '{provider_name}' (the lead agent's) is not a built-in provider, is not a \
             declared account (no [providers.{provider_name}] with a vendor `kind` — declare one \
             with `rupu auth login --account {provider_name} --kind <vendor>`), and is not \
             declared as [providers.{provider_name}] with kind = \"openai-compatible\" and a \
             base_url in config.toml"
        );
    }

    // The id is minted exactly once, here: a detached parent hands it to its
    // child (`--run-id`), which runs the foreground path below under it.
    let run_id = match run_id {
        Some(id) => {
            validate_run_id(&id)?;
            id
        }
        None => new_run_id(),
    };
    if detach {
        return spawn_detached(
            def_name,
            &def.name,
            &run_id,
            &global,
            global_definition_only,
            format,
        )
        .await;
    }
    let run_dir = agentiflow_dir(&global).join(&run_id);

    // Netflow sink for the launch itself — the SCM registry's discovery, the
    // lead provider's pre-flight build and the generation provider — into
    // this run's ledger. Its transcript half lands in `lead/netflow.jsonl`
    // (no round transcript exists yet). Each round's own provider and `bash`
    // get a per-round sink from the assembler: the same ledger (it is keyed
    // by the run id), and that round's transcript.
    // An agentiflow is its own root and tees into no coordinator stream
    // (spec 2026-10-14 remote netflow transport §N1), so nothing beneath it
    // tees either.
    let netflow = crate::netflow_sink::for_run(
        &global,
        project_root.as_deref(),
        &run_id,
        &run_dir.join("lead").join("netflow.jsonl"),
        None,
    );
    let netflow_sink = netflow.sink.clone();

    let body = launch(
        def,
        active,
        spec,
        cfg,
        &global,
        project_root,
        &pwd,
        run_id.clone(),
        run_dir.clone(),
        netflow_sink,
        cfg_paths.customer_slug.clone(),
    )
    .await;

    // Flush the ledger on the success AND failure paths (see `cmd/run.rs`).
    netflow.finish().await;
    let (name, outcome) = body?;

    let record_code = AgentiflowRecord::read(&run_dir)
        .ok()
        .and_then(|r| r.stop_reason);
    match format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json => formats::print_json(&RunReport::new(
            &run_id,
            &name,
            &run_dir,
            record_code,
            &outcome,
        ))?,
        _ => {
            println!("{}", outcome.summary);
            println!(
                "run: {run_id}  ({})",
                run_dir.join("agentiflow.json").display()
            );
        }
    }
    Ok(())
}

/// The hidden detached-child pin narrows only definition lookup. A missing
/// global file is an error even when a project has a same-named definition.
fn locate_run_definition(
    global: &Path,
    project: Option<&Path>,
    name: &str,
    global_definition_only: bool,
) -> Result<(PathBuf, AgentiflowDef), rupu_agentiflow::DefLookupError> {
    locate_agentiflow_def(
        global,
        if global_definition_only {
            None
        } else {
            project
        },
        name,
    )
}

/// A run id a caller supplied (`--run-id`) names a directory under
/// `<global>/agentiflows/`, so it must look like one `new_run_id` mints: `af_`
/// and a plain token, never a path.
fn validate_run_id(id: &str) -> anyhow::Result<()> {
    let token = id.strip_prefix("af_").unwrap_or_default();
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        anyhow::bail!("`{id}` is not a valid agentiflow run id (expected `af_` and a token)");
    }
    Ok(())
}

/// What the re-exec'd child of `run --detach` is invoked with: the plain
/// foreground `run`, under the id the parent minted. `--` keeps a definition
/// name from being read as a flag.
fn detached_argv(def_name: &str, run_id: &str, global_definition_only: bool) -> RunArgv {
    RunArgv::Agentiflow(AgentiflowRun {
        definition: def_name.to_string(),
        run_id: run_id.to_string(),
        global_definition_only,
    })
}

/// `--format json` for a detached `agentiflow run`.
#[derive(Serialize)]
struct DetachedReport {
    kind: &'static str,
    version: u8,
    id: String,
    name: String,
    run_dir: String,
}

/// The file a detached run's stderr is kept in, under its run directory.
const DETACH_LOG: &str = "detach.log";

/// How long the parent of `run --detach` waits to learn the child started.
const DETACH_STARTUP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How the child of `run --detach` was doing when the parent stopped waiting.
#[derive(Debug)]
enum Startup {
    /// The run's record exists: the run started.
    Started,
    /// The child exited without ever writing a record: it failed to start.
    Exited(std::process::ExitStatus),
    /// Neither, within the wait (a very slow provider start, say).
    Pending,
}

/// Wait for `child` to either write the run's record (it started) or exit
/// without one (it did not). The record is written before the first round, so
/// a healthy start resolves in milliseconds and `--detach` stays quick.
async fn await_startup(
    child: &mut std::process::Child,
    run_dir: &Path,
    wait: std::time::Duration,
) -> std::io::Result<Startup> {
    let record = run_dir.join("agentiflow.json");
    let deadline = std::time::Instant::now() + wait;
    loop {
        if record.exists() {
            return Ok(Startup::Started);
        }
        if let Some(status) = child.try_wait()? {
            // It may have written the record in the instant before it exited.
            return Ok(if record.exists() {
                Startup::Started
            } else {
                Startup::Exited(status)
            });
        }
        if std::time::Instant::now() >= deadline {
            return Ok(Startup::Pending);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// The last few KiB of a detached run's log, for an error message.
fn log_tail(log: &Path) -> String {
    const TAIL: u64 = 4096;
    let tail = std::fs::File::open(log).and_then(|mut f| {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        Ok(buf)
    });
    match tail {
        Ok(buf) if !buf.iter().all(u8::is_ascii_whitespace) => {
            String::from_utf8_lossy(&buf).trim().to_string()
        }
        Ok(_) => "(it printed nothing)".to_string(),
        Err(e) => format!("(its log {} could not be read: {e})", log.display()),
    }
}

/// The parent half of `run --detach`: start this binary again as the run,
/// detached ([`start_detached`]), and print the id once the run has started,
/// without waiting for it to finish.
async fn spawn_detached(
    def_name: &str,
    name: &str,
    run_id: &str,
    global: &Path,
    global_definition_only: bool,
    format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("locate the rupu binary to detach")?;
    let run_dir = agentiflow_dir(global).join(run_id);
    match start_detached(&exe, def_name, run_id, global, None, global_definition_only).await? {
        DetachedStart::Started => {}
        DetachedStart::Pending { log } => eprintln!(
            "agentiflow {name}: run {run_id} had not started after {}s; it is still going in \
             the background. Its output is in {}",
            DETACH_STARTUP_WAIT.as_secs(),
            log.display()
        ),
    }

    match format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json => formats::print_json(&DetachedReport {
            kind: "agentiflow_run_detached",
            version: 1,
            id: run_id.to_string(),
            name: name.to_string(),
            run_dir: run_dir.display().to_string(),
        })?,
        _ => println!("agentiflow {name}: run {run_id} (detached)"),
    }
    Ok(())
}

/// How a detached run was doing when [`start_detached`] stopped waiting.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DetachedStart {
    /// Its record exists: the run started.
    Started,
    /// Neither started nor exited within [`DETACH_STARTUP_WAIT`]; still going,
    /// its output in `log`.
    Pending { log: PathBuf },
}

/// Why [`start_detached`] has no run to show.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DetachError {
    /// The child could not be spawned.
    #[error("{0}")]
    Spawn(String),
    /// The child exited before it wrote the run's record; its log tail.
    #[error("the detached agentiflow exited ({status}) before it started:\n{tail}")]
    Exited {
        status: std::process::ExitStatus,
        tail: String,
    },
}

/// The detached child of `run --detach`: `exe agentiflow run --run-id <id>
/// -- <def>` ([`detached_argv`]), started in `cwd` (this process's own when
/// `None`) with `RUPU_HOME` pinned to `global` and its stderr kept in
/// `<run dir>/detach.log`, the child kept so it can be watched.
pub(crate) fn detached_spawn_spec(
    exe: &Path,
    def_name: &str,
    run_id: &str,
    global: &Path,
    cwd: Option<&Path>,
    global_definition_only: bool,
) -> SpawnSpec {
    let mut launch = SpawnSpec::new(exe, detached_argv(def_name, run_id, global_definition_only));
    launch.env = vec![("RUPU_HOME".into(), global.as_os_str().to_owned())];
    launch.stdio = SpawnStdio::Log(agentiflow_dir(global).join(run_id).join(DETACH_LOG));
    launch.keep_child = true;
    launch.cwd = cwd.map(Path::to_path_buf);
    launch
}

/// Start `exe` again as the run of `def_name` under `run_id`, detached, and
/// return once the run has started (or is still starting after
/// [`DETACH_STARTUP_WAIT`]). What `run --detach` and the control plane's
/// `POST /api/agentiflows` both run.
///
/// Detached like the CP's launchers and the fleet's unit launcher
/// (`rupu_launch::Subprocess`), through `rupu_runtime::spawn`: its own process
/// group (so a Ctrl-C at this terminal or this process exiting does not take the run
/// down), stdin/stdout null, and `RUPU_HOME` pinned to the home this process
/// resolved so the child records the run where the id printed here is looked
/// for. The child is the process that runs `run_agentiflow`, so the
/// `runner_pid` it stamps is the detached process: what `stop` and the orphan
/// reaper signal.
///
/// A detached run that cannot start must not look like one that did, so this
/// is a handshake. The child's stderr goes to `<run dir>/detach.log` (the run
/// directory is made first; `run_agentiflow` accepts one that exists and
/// refuses only an existing record), and this waits for the record to
/// appear (started) or for the child to exit without one (failed: its log is
/// the error, and the record-less directory is removed).
pub(crate) async fn start_detached(
    exe: &Path,
    def_name: &str,
    run_id: &str,
    global: &Path,
    cwd: Option<&Path>,
    global_definition_only: bool,
) -> Result<DetachedStart, DetachError> {
    let run_dir = agentiflow_dir(global).join(run_id);
    std::fs::create_dir_all(&run_dir)
        .map_err(|e| DetachError::Spawn(format!("create {}: {e}", run_dir.display())))?;
    let log_path = run_dir.join(DETACH_LOG);

    let launch = detached_spawn_spec(exe, def_name, run_id, global, cwd, global_definition_only);
    // Owned by the guard from here on: whichever way this returns, or if the
    // caller drops it mid-wait (a client that hung up), the child is reaped
    // when it ends.
    let mut child = match rupu_runtime::spawn::spawn_detached(launch) {
        Ok(spawned) if spawned.child.is_some() => ReapOnDrop(spawned.child, spawned.managed),
        Ok(_) => {
            return Err(DetachError::Spawn(
                "the detached agentiflow's child was not kept".into(),
            ))
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&run_dir);
            return Err(DetachError::Spawn(format!("detach {}: {e}", exe.display())));
        }
    };

    let startup = match await_startup(child.get(), &run_dir, DETACH_STARTUP_WAIT).await {
        Ok(startup) => startup,
        Err(e) => {
            // Nothing can say whether it started: stop it, so it does not
            // run on unreported, and leave nothing behind.
            let _ = child.get().kill();
            let _ = std::fs::remove_dir_all(&run_dir);
            return Err(DetachError::Spawn(format!(
                "wait for the detached run to start: {e}"
            )));
        }
    };
    match startup {
        Startup::Started => Ok(DetachedStart::Started),
        Startup::Pending => Ok(DetachedStart::Pending { log: log_path }),
        Startup::Exited(status) => {
            // Read the log before the directory that holds it goes.
            let tail = log_tail(&log_path);
            let _ = std::fs::remove_dir_all(&run_dir);
            Err(DetachError::Exited { status, tail })
        }
    }
}

/// A detached child that is reaped on a thread when this is dropped, so a
/// long-lived caller (`cp serve`) is never left holding a zombie whose pid
/// still reads as running (off Linux nothing tells a zombie from a live
/// process, so its run would stay `running` and never be reaped). A child
/// already collected by `try_wait` is waited on again at once.
struct ReapOnDrop(
    Option<std::process::Child>,
    Option<rupu_runtime::spawn::ManagedChild>,
);

impl ReapOnDrop {
    fn get(&mut self) -> &mut std::process::Child {
        self.0.as_mut().expect("the child is only taken on drop")
    }
}

impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let managed = self.1.take();
            std::thread::spawn(move || {
                if child.wait().is_ok() {
                    if let Some(owner) = managed {
                        if let Err(error) = owner.observe_exit() {
                            tracing::warn!(%error, "managed agentiflow exit could not be recorded");
                        }
                    }
                }
            });
        }
    }
}

/// Everything after the netflow sink exists: the run's assembler, the lead's
/// provider pre-validated, generation classified, the options assembled and
/// the run driven to a stop. Split from [`run_cmd`] so the ledger is flushed
/// on every path out of it.
#[allow(clippy::too_many_arguments)]
async fn launch(
    def: AgentiflowDef,
    active: rupu_coverage::ActiveSet,
    spec: rupu_agent::AgentSpec,
    cfg: rupu_config::Config,
    global: &Path,
    project_root: Option<std::path::PathBuf>,
    workspace: &Path,
    run_id: String,
    run_dir: std::path::PathBuf,
    sink: Arc<dyn rupu_netflow::FlowSink>,
    customer: Option<String>,
) -> anyhow::Result<(String, EnvelopeOutcome)> {
    let resolver = Arc::new(crate::accounts::resolver_for(&cfg));
    // The workspace's record (its id rides every round's `RunStart`).
    let ws = rupu_workspace::upsert(
        &rupu_workspace::WorkspaceStore {
            root: global.join("workspaces"),
        },
        workspace,
    )?;
    // The lead's MCP connector tools (R6), its `[findings]` base (R5) and the
    // capture backend for its `bash` — what every run is assembled with.
    let scm = Arc::new(rupu_scm::Registry::discover(resolver.as_ref(), &cfg, sink.clone()).await);
    let findings = crate::findings_opts::base_options(global, &cfg.findings);
    let net_capture = crate::netflow_sink::net_capture(&cfg.netflow).await;
    let pricing = cfg.pricing.clone();
    // The catalog the runs read (the lead itself reads the one rooted at
    // its workspace, which `run_agentiflow` hands it).
    let catalog = Arc::new(rupu_orchestrator::FsCatalog::for_project_root(
        global,
        project_root.as_deref(),
    ));
    let assembler =
        rupu_runtime::assembly::RunAssembler::new(rupu_runtime::assembly::AssemblyContext {
            global: global.to_path_buf(),
            project_root,
            config: cfg,
            customer,
            resolver: Arc::clone(&resolver),
            scm: Some(scm),
            findings,
            net_capture: Some(net_capture),
            catalog: Some(catalog),
        });

    // The lead's provider, built once now so a missing credential or bad
    // config fails the launch; each round then builds its own.
    let prepared = match assembler
        .prepare_provider(&spec, &Default::default(), sink.clone())
        .await
    {
        Ok(p) => p,
        Err(rupu_runtime::AssembleError::ProviderBuild {
            provider, source, ..
        }) => {
            return Err(anyhow::Error::new(source)
                .context(format!("build the lead's provider `{provider}`")))
        }
        Err(e) => return Err(anyhow::Error::new(e).context("build the lead's provider")),
    };
    let (provider_name, model) = (prepared.provider_name.clone(), prepared.model.clone());
    drop(prepared);

    let generation = generation_capability(
        resolver,
        &assembler.context().config,
        &provider_name,
        &model,
        sink,
    )
    .await?;

    // What the lead file declares, exactly. `rupu run` treats an absent
    // `tools:` as the default grant; an autonomous lead (it runs under bypass
    // permission) gets none of them unless it asks. `run_agentiflow` adds
    // `findings.report` and the fleet tools on top either way.
    let mut lead = spec;
    lead.tools = Some(lead.tools.unwrap_or_default());

    let name = def.name.clone();
    let opts = RunAgentiflowOpts {
        def,
        workspace: workspace.to_path_buf(),
        global: global.to_path_buf(),
        active,
        started: chrono::Utc::now(),
        now: Box::new(chrono::Utc::now),
        assembler,
        workspace_id: ws.id,
        lead: LeadInputs {
            agent: lead,
            provider: LeadProvider::Assembled,
        },
        run_id: run_id.clone(),
        // Production: `rupu_launch::Subprocess` over this binary.
        process_backend: None,
        generation,
        // The layered `[pricing]` config (global, then project, with the
        // `[providers.*].kind` account map attached by the loader) over the
        // built-in vendor prices: what `budget.usd` is metered with. A lead
        // model neither prices makes `run_agentiflow` warn that the cap is not
        // enforced.
        pricing,
    };

    eprintln!("agentiflow {name}: run {run_id}");
    // `run_agentiflow` creates and drops the lead driver's runtime, so it must
    // run from a blocking context, never on this async worker.
    let joined = tokio::task::spawn_blocking(move || run_agentiflow(opts)).await;
    match joined {
        Ok(Ok(outcome)) => Ok((name, outcome)),
        Ok(Err(e)) => Err(anyhow::Error::new(e).context(format!("agentiflow run {run_id}"))),
        Err(join_err) => {
            let why = panic_message(join_err);
            // A panic skips the run's own bookkeeping; don't leave the record
            // claiming `running`.
            mark_failed(&run_dir, &why);
            Err(anyhow!("agentiflow run {run_id} aborted: {why}"))
        }
    }
}

/// The lead's `workflows.generate` capability, or `None` when it cannot be
/// offered ([`rupu_launch::Generation::resolve`]).
async fn generation_capability(
    resolver: Arc<dyn CredentialResolver>,
    cfg: &rupu_config::Config,
    lead_provider: &str,
    lead_model: &str,
    sink: Arc<dyn rupu_netflow::FlowSink>,
) -> anyhow::Result<Option<GenerationCapability>> {
    rupu_launch::Generation::resolve(resolver, cfg, lead_provider, lead_model, sink)
        .await
        .map_err(|e| anyhow::Error::new(e).context("build the generation provider"))
}

fn panic_message(e: tokio::task::JoinError) -> String {
    if !e.is_panic() {
        return e.to_string();
    }
    let payload = e.into_panic();
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "the run panicked".to_string())
}

/// Best-effort: a run whose worker panicked never wrote its final record, so
/// close it out as failed. Leaves a record that already finished alone.
fn mark_failed(run_dir: &Path, why: &str) {
    let Ok(mut record) = AgentiflowRecord::read(run_dir) else {
        return;
    };
    if record.status != "running" {
        return;
    }
    record.status = "failed".into();
    record.stop_reason = Some(format!("error: {why}"));
    record.ended_at = Some(chrono::Utc::now());
    record.runner_pid = None;
    if let Err(e) = record.write(run_dir) {
        tracing::warn!(error = %e, "could not record the aborted agentiflow run");
    }
}

// ---- `list` / `status` ------------------------------------------------------

/// `<global>/agentiflows/` holds run directories (`af_<ULID>/`) AND the
/// definition files (`<name>.yaml`) the runs were started from. Only the former
/// are runs, so a candidate must be an `af_`-prefixed DIRECTORY.
const RUN_DIR_PREFIX: &str = "af_";

/// The names of every run directory under `<global>/agentiflows/`, whether or
/// not its record is readable (`status` wants to say why a record is unreadable
/// rather than pretend the run does not exist).
fn run_dir_names(global: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(agentiflow_dir(global)) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with(RUN_DIR_PREFIX))
        .collect()
}

/// Every run with a readable `agentiflow.json`, newest first (by `started_at`,
/// the id breaking ties so the order is stable). A directory without a parseable
/// record (a run being laid out, a hand-made stray) is skipped, as the other
/// run listers do.
fn read_runs(global: &Path) -> Vec<AgentiflowRecord> {
    let root = agentiflow_dir(global);
    let mut runs: Vec<AgentiflowRecord> = run_dir_names(global)
        .into_iter()
        .filter_map(|name| {
            let mut record = AgentiflowRecord::read(&root.join(&name)).ok()?;
            // The directory is what `status` resolves, so it names the run.
            record.id = name;
            Some(record)
        })
        .collect();
    runs.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    runs
}

/// One row of `agentiflow list`.
#[derive(Debug, Clone, Serialize)]
struct ListRow {
    id: String,
    name: String,
    status: String,
    stop_reason: Option<String>,
    rounds: u32,
    goals_met: usize,
    goals_total: usize,
    started_at: DateTime<Utc>,
}

/// `--format json` for `agentiflow list`.
#[derive(Debug, Serialize)]
struct ListReport {
    kind: &'static str,
    version: u8,
    rows: Vec<ListRow>,
}

fn list_rows(global: &Path) -> Vec<ListRow> {
    read_runs(global)
        .into_iter()
        .map(|r| ListRow {
            goals_met: r.goals.iter().filter(|g| g.met).count(),
            goals_total: r.goals.len(),
            id: r.id,
            name: r.name,
            status: r.status,
            stop_reason: r.stop_reason,
            rounds: r.rounds,
            started_at: r.started_at,
        })
        .collect()
}

struct ListOutput {
    prefs: crate::cmd::ui::UiPrefs,
    report: ListReport,
}

impl CollectionOutput for ListOutput {
    type JsonReport = ListReport;
    type CsvRow = ListRow;

    fn command_name(&self) -> &'static str {
        "agentiflow list"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.report.rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&[
            "id",
            "name",
            "status",
            "stop_reason",
            "rounds",
            "goals_met",
            "goals_total",
            "started_at",
        ])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        if self.report.rows.is_empty() {
            println!(
                "(no agentiflow runs found)\n\nStart one with `rupu agentiflow run <def>`; \
                 definitions live under `.rupu/agentiflows/` (project) or `~/.rupu/agentiflows/` \
                 (global)."
            );
            return Ok(());
        }
        println!("{}", render_list_table(&self.report.rows, &self.prefs));
        Ok(())
    }
}

fn render_list_table(rows: &[ListRow], prefs: &crate::cmd::ui::UiPrefs) -> String {
    use crate::output::entity_table::{CellValue, EntityTable};

    let mut table = EntityTable::new(
        prefs,
        prefs.render_opts(),
        vec!["ID", "NAME", "STATUS", "STOP", "ROUNDS", "GOALS", "STARTED"],
    )
    .with_summary("agentiflow run");
    for row in rows {
        table = table.row(vec![
            CellValue::Id(row.id.clone()),
            CellValue::Name(row.name.clone()),
            CellValue::Status(row.status.clone()),
            row.stop_reason
                .clone()
                .map(CellValue::Text)
                .unwrap_or(CellValue::Missing),
            CellValue::Text(row.rounds.to_string()),
            if row.goals_total == 0 {
                CellValue::Missing
            } else {
                CellValue::Text(format!("{}/{}", row.goals_met, row.goals_total))
            },
            CellValue::Timestamp(row.started_at),
        ]);
    }
    table.render(Utc::now())
}

/// Table preferences for `list`: the layered config's `[ui]`, read tolerantly
/// (a malformed config must not stop a listing), plus the global table flags.
fn table_prefs(absolute: bool, all_columns: bool) -> anyhow::Result<crate::cmd::ui::UiPrefs> {
    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    let cfg = paths::load_config_for_display(&global, project_root.as_deref(), &pwd, true);
    Ok(
        crate::cmd::ui::UiPrefs::resolve(&cfg.ui, false, None, None, None)
            .with_table_flags(absolute, all_columns),
    )
}

fn list_cmd(format: Option<OutputFormat>, absolute: bool, all_columns: bool) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let output = ListOutput {
        prefs: table_prefs(absolute, all_columns)?,
        report: ListReport {
            kind: "agentiflow_list",
            version: 1,
            rows: list_rows(&global),
        },
    };
    output_report::emit_collection(format, &output)
}

/// One goal in `agentiflow status`: the record's pass/fail and progress, joined
/// by id to what the run's definition snapshot says the goal is.
#[derive(Debug, Serialize)]
struct StatusGoal {
    id: String,
    met: bool,
    current: u64,
    target: u64,
    /// The goal's objective, from the run's `agentiflow.yaml` snapshot.
    objective: Option<String>,
    /// The goal's predicate in words (findings / asset / count / depth /
    /// verification), from the same snapshot.
    predicate: Option<String>,
    required: Option<bool>,
}

/// Budget as far as a run records it: the definition's caps, the state the
/// last finished round saw (`ok` / `soft` / `hard:<dimension>`), and what has
/// been spent so far.
#[derive(Debug, Serialize)]
struct StatusBudget {
    state: Option<String>,
    caps: Option<Budget>,
    /// USD spent, as of the last finished round while the run is going and
    /// final once it has stopped. `None` when the record carries no spend (it
    /// predates metering, or no round has finished) so only the tokens could
    /// be recovered from the ledgers.
    spent_usd: Option<f64>,
    /// Billable (input + output) tokens spent.
    spent_tokens: u64,
    /// `(provider, model)` buckets in the run's ledger that spent billable
    /// tokens but have no price, so their spend is `$0` against `budget.usd`.
    /// Non-empty with a usd cap set means the cap silently under-counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unpriced: Vec<UnpricedLine>,
}

/// A `(provider, model)` bucket the current pricing config cannot price.
#[derive(Debug, Serialize)]
struct UnpricedLine {
    provider: String,
    model: String,
    tokens: u64,
}

/// The tokens a run's ledgers hold, for a record that carries no spend: the
/// flow's `usage.jsonl` (the lead's calls, and a rollup copy of every call a
/// child it launched made, W7) plus, for a run from before the children
/// ledger, the `usage.jsonl` of every unit under `units/<id>/` (its ledger is
/// `<global>/runs/<id>/usage.jsonl`). Best-effort, like the fold itself: a
/// ledger that is missing or unreadable adds nothing.
/// The usage ledgers this flow's spend is folded from: its own (the lead's
/// rows and every launched unit's rollup copies), plus each unit's own ledger
/// found through `units/<id>/` for runs that predate the rollup-row layout.
/// `price_ledgers` dedups by row id, so a unit present in both counts once.
fn ledger_paths(global: &Path, run_dir: &Path) -> Vec<PathBuf> {
    let mut unit_ids: Vec<String> = std::fs::read_dir(run_dir.join("units"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    unit_ids.sort();
    let mut ledgers = vec![run_dir.join("usage.jsonl")];
    ledgers.extend(
        unit_ids
            .into_iter()
            .map(|id| global.join("runs").join(id).join("usage.jsonl")),
    );
    ledgers
}

/// The pricing config `rupu agentiflow status` prices a run's ledger with: the
/// global `[pricing]` layer over the built-in vendor table. Global-only and
/// best-effort (an unreadable config prices through the built-ins alone), the
/// same contract `rupu models` uses.
fn status_pricing(global: &Path) -> rupu_config::PricingConfig {
    rupu_config::layer_files_locked(rupu_config::LayerPaths::global_only(
        &global.join("config.toml"),
    ))
    .map(|c| c.pricing)
    .unwrap_or_default()
}

/// `--format json` for `agentiflow status`.
#[derive(Debug, Serialize)]
struct StatusReport {
    kind: &'static str,
    version: u8,
    id: String,
    name: String,
    codename: Option<String>,
    status: String,
    /// The stable code persisted in `agentiflow.json`.
    stop_reason: Option<String>,
    rounds: u32,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    engagement_profiles: Vec<String>,
    run_dir: String,
    goals: Vec<StatusGoal>,
    budget: StatusBudget,
    /// The definition's coverage target. A run does not persist the live
    /// fraction, only that it stopped on `coverage_reached`.
    coverage_target: Option<CoverageTarget>,
}

/// A goal predicate in words: what `target:` asks for, plus the verification bar.
fn describe_target(target: &GoalTarget, verify_with: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(f) = &target.findings {
        parts.push(match &f.classification {
            Some(c) => format!("findings classified {c}"),
            None => "findings".to_string(),
        });
    }
    if let Some(a) = &target.asset {
        let locator = a
            .locator
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(if locator.is_empty() {
            format!("asset {}", a.kind)
        } else {
            format!("asset {} ({locator})", a.kind)
        });
    }
    if let Some(n) = target.count_gte {
        parts.push(format!("count >= {n}"));
    }
    if let Some(d) = &target.depth_at_least {
        parts.push(format!("depth >= {d}"));
    }
    if target.verified || verify_with.is_some() {
        let mut v = String::from("verified");
        if let Some(agent) = verify_with {
            v.push_str(&format!(" by {agent}"));
        }
        if matches!(
            target.verify_check,
            Some(rupu_agentiflow::VerifyCheck::WithPoc)
        ) {
            v.push_str(" with a PoC");
        }
        parts.push(v);
    }
    parts.join(", ")
}

/// The budget state the last finished round recorded in `events.jsonl`, if any.
/// Best-effort: the log is a local, minimal append and may be absent or partial.
fn last_round_budget(run_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(run_dir.join("events.jsonl")).ok()?;
    raw.lines().rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        if v.get("kind")?.as_str()? != "round" {
            return None;
        }
        Some(v.get("budget")?.as_str()?.to_string())
    })
}

/// Resolve `fragment` to a run directory name the way every other entity list
/// does (full id, the compact form `list` prints, or a unique prefix/suffix).
fn resolve_run_id(global: &Path, fragment: &str) -> anyhow::Result<String> {
    use crate::output::ids::{self, Resolution};
    let names = run_dir_names(global);
    match ids::resolve(&names, fragment) {
        Resolution::Unique(id) => Ok(id),
        Resolution::NotFound => Err(anyhow!(
            "no agentiflow run matches '{fragment}' (not found under {}; see `rupu agentiflow list`)",
            agentiflow_dir(global).display()
        )),
        Resolution::Ambiguous(matches) => Err(anyhow!(
            "`{fragment}` matches more than one agentiflow run: {}",
            matches.join(", ")
        )),
    }
}

fn load_status(global: &Path, fragment: &str) -> anyhow::Result<StatusReport> {
    let id = resolve_run_id(global, fragment)?;
    let run_dir = agentiflow_dir(global).join(&id);
    let record = AgentiflowRecord::read(&run_dir)
        .with_context(|| format!("read {}", run_dir.join("agentiflow.json").display()))?;
    // The definition the run started from. Best-effort: it adds each goal's
    // objective and predicate and the budget caps, but the record alone is the
    // state of record.
    let def = std::fs::read_to_string(run_dir.join("agentiflow.yaml"))
        .ok()
        .and_then(|raw| AgentiflowDef::parse_str(&raw).ok());

    // Price the run's ledger with the current config. This lets a record with
    // no stamped spend (an older build, or no round finished yet) show real usd
    // instead of "n/a" through a long first round, AND names every model the
    // usd cap cannot price — the loud signal the budget meter otherwise only
    // logs once, out of the operator's sight.
    let pricing = status_pricing(global);
    let priced = rupu_agentiflow::price_ledgers(&ledger_paths(global, &run_dir), &pricing);
    let (spent_usd, spent_tokens) = if record.spent_usd.is_some() || record.spent_tokens > 0 {
        // The record's stamped spend is authoritative (metered with the pricing
        // the run used); the ledger only fills in a record that has none.
        (record.spent_usd, record.spent_tokens)
    } else if priced.tokens > 0 {
        (Some(priced.usd), priced.tokens)
    } else {
        (None, 0)
    };
    let unpriced = priced
        .unpriced
        .into_iter()
        .map(|m| UnpricedLine {
            provider: m.provider,
            model: m.model,
            tokens: m.tokens,
        })
        .collect();

    let goals = record
        .goals
        .iter()
        .map(|g| {
            let def_goal = def
                .as_ref()
                .and_then(|d| d.goals.iter().find(|dg| dg.id == g.id));
            StatusGoal {
                id: g.id.clone(),
                met: g.met,
                current: g.current,
                target: g.target,
                objective: def_goal.map(|dg| dg.objective.trim().to_string()),
                predicate: def_goal
                    .map(|dg| describe_target(&dg.target, dg.verify_with.as_deref())),
                required: def_goal.map(|dg| dg.required),
            }
        })
        .collect();

    Ok(StatusReport {
        kind: "agentiflow_status",
        version: 1,
        id,
        name: record.name,
        codename: record.codename,
        status: record.status,
        stop_reason: record.stop_reason,
        rounds: record.rounds,
        started_at: record.started_at,
        ended_at: record.ended_at,
        engagement_profiles: record.engagement_profiles,
        run_dir: run_dir.display().to_string(),
        goals,
        budget: StatusBudget {
            state: last_round_budget(&run_dir),
            caps: def.as_ref().and_then(|d| d.budget.clone()),
            spent_usd,
            spent_tokens,
            unpriced,
        },
        coverage_target: def.and_then(|d| d.coverage),
    })
}

struct StatusOutput {
    report: StatusReport,
}

impl DetailOutput for StatusOutput {
    type JsonReport = StatusReport;

    fn command_name(&self) -> &'static str {
        "agentiflow status"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn render_human(&self) -> anyhow::Result<()> {
        print!("{}", render_status(&self.report));
        Ok(())
    }
}

fn render_status(r: &StatusReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = write!(out, "agentiflow {}  ({})", r.name, r.id);
    if let Some(codename) = &r.codename {
        let _ = write!(out, "  {codename}");
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "  status:    {}{}",
        r.status,
        r.stop_reason
            .as_deref()
            .map(|s| format!("  (stopped: {s})"))
            .unwrap_or_default()
    );
    let _ = writeln!(out, "  rounds:    {}", r.rounds);
    let _ = writeln!(
        out,
        "  started:   {}",
        r.started_at.format("%Y-%m-%d %H:%M:%S UTC")
    );
    if let Some(ended) = r.ended_at {
        let _ = writeln!(
            out,
            "  ended:     {}",
            ended.format("%Y-%m-%d %H:%M:%S UTC")
        );
    }
    let _ = writeln!(out, "  profiles:  {}", r.engagement_profiles.join(", "));

    let met = r.goals.iter().filter(|g| g.met).count();
    let _ = writeln!(out, "\ngoals: {met}/{} met", r.goals.len());
    for g in &r.goals {
        let _ = writeln!(
            out,
            "  {} {}  {}/{}{}",
            if g.met { "✓" } else { "○" },
            g.id,
            g.current,
            g.target,
            match g.required {
                Some(false) => "  (optional)",
                _ => "",
            }
        );
        if let Some(objective) = &g.objective {
            let _ = writeln!(out, "      {objective}");
        }
        if let Some(predicate) = g.predicate.as_deref().filter(|p| !p.is_empty()) {
            let _ = writeln!(out, "      predicate: {predicate}");
        }
    }

    let _ = writeln!(
        out,
        "\nbudget: {}",
        r.budget.state.as_deref().unwrap_or("(no round recorded)")
    );
    if let Some(b) = &r.budget.caps {
        let mut caps: Vec<String> = Vec::new();
        if let Some(v) = b.usd {
            caps.push(format!("usd {v}"));
        }
        if let Some(v) = b.tokens {
            caps.push(format!("tokens {v}"));
        }
        if let Some(v) = &b.wall_clock {
            caps.push(format!("wall clock {v}"));
        }
        if let Some(v) = b.rounds {
            caps.push(format!("rounds {v}"));
        }
        if !caps.is_empty() {
            let _ = writeln!(out, "  caps: {}", caps.join(", "));
        }
    }
    let _ = writeln!(
        out,
        "  spent: {}, {} tokens",
        r.budget
            .spent_usd
            .map_or_else(|| "usd n/a".to_string(), |usd| format!("${usd:.4}")),
        r.budget.spent_tokens
    );
    // Loud when a usd cap is declared but some of the run's spend cannot be
    // priced: that spend counts as $0, so the cap under-counts (or, if nothing
    // prices, cannot fire at all). Silence here is how a $100k cap looks live
    // while most of the real spend goes uncounted.
    if r.budget.caps.as_ref().and_then(|c| c.usd).is_some() && !r.budget.unpriced.is_empty() {
        let cap = r.budget.caps.as_ref().and_then(|c| c.usd).unwrap();
        let models: Vec<String> = r
            .budget
            .unpriced
            .iter()
            .map(|m| format!("{}/{} ({} tokens)", m.provider, m.model, m.tokens))
            .collect();
        let _ = writeln!(
            out,
            "  ⚠ budget.usd (${cap}) under-counts: no price for {}.",
            models.join(", ")
        );
        let _ = writeln!(
            out,
            "    That spend counts as $0 against the cap. Add [pricing.<provider>.\"<model>\"] \
             entries (budget.tokens/rounds/wall_clock still apply)."
        );
    }

    if let Some(c) = &r.coverage_target {
        let _ = writeln!(
            out,
            "\ncoverage target: {:.0}%{}{}",
            c.reach * 100.0,
            c.depth
                .as_deref()
                .map(|d| format!(" at depth {d}"))
                .unwrap_or_default(),
            if r.stop_reason.as_deref() == Some("coverage_reached") {
                "  (reached)"
            } else {
                ""
            }
        );
    }
    out
}

fn status_cmd(id: &str, format: Option<OutputFormat>) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let report = load_status(&global, id)?;
    output_report::emit_detail(format, &StatusOutput { report })
}

// ---- `send` / `stop` --------------------------------------------------------

/// Resolve `fragment` to a run and read its record. The run directory comes
/// back with it: the control queue lives there.
fn load_run(
    global: &Path,
    fragment: &str,
) -> anyhow::Result<(String, std::path::PathBuf, AgentiflowRecord)> {
    let id = resolve_run_id(global, fragment)?;
    let run_dir = agentiflow_dir(global).join(&id);
    let record = AgentiflowRecord::read(&run_dir)
        .with_context(|| format!("read {}", run_dir.join("agentiflow.json").display()))?;
    Ok((id, run_dir, record))
}

/// Send `message` to the run's lead as the operator. Returns what to print:
/// the message's id, and every recipient it did not reach and why.
fn send(
    global: &Path,
    fragment: &str,
    message: &str,
    now: bool,
    caps: rupu_fleet::BusCaps,
) -> anyhow::Result<String> {
    use rupu_runtime::services::operator::{MessageRoot, OperatorSendError};
    let id = resolve_run_id(global, fragment)?;
    let root = MessageRoot::resolve(global, &id)?;
    let msg = rupu_fleet::OperatorMessage {
        expected_run_id: None,
        to: rupu_fleet::Address::Lead,
        body: message.to_string(),
        urgent: now,
        via: rupu_fleet::OperatorVia::Cli,
        viewer: None,
        client: None,
    };
    let receipt = root
        .operator_send(global, msg, caps, &rupu_orchestrator::runs::pid_is_running)
        .map_err(|e| match e {
            OperatorSendError::Invalid(why) => anyhow!(why),
            OperatorSendError::NotLive(why) => anyhow!("{why}: it takes no message"),
            OperatorSendError::Bus(e) => anyhow!(e).context(format!("send to the lead of {id}")),
        })?;
    let mut lines = vec![format!("sent {} to lead of {id}", receipt.id())];
    lines.extend(crate::cmd::message::undelivered_lines(&receipt));
    Ok(lines.join("\n"))
}

fn send_cmd(fragment: &str, message: &str, now: bool) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let caps = crate::cmd::message::messaging_caps(&global)?;
    println!("{}", send(&global, fragment, message, now, caps)?);
    Ok(())
}

/// Stop a run, gracefully (a queued stop the envelope honours at the next round
/// boundary) or, with `now`, the hard stop in `rupu_agentiflow::hard_stop`.
/// Returns the line to print. The hard stop blocks (it gives the units a grace
/// before SIGKILL): call this from `spawn_blocking` in async code.
fn stop(global: &Path, fragment: &str, now: bool) -> anyhow::Result<String> {
    if now {
        // `hard_stop` reads the record itself and judges it twice (before and
        // after the grace), so only the id is resolved here.
        let id = resolve_run_id(global, fragment)?;
        let run_dir = agentiflow_dir(global).join(&id);
        let outcome = hard_stop(&run_dir, Utc::now())
            .with_context(|| format!("hard-stop {}", run_dir.join("agentiflow.json").display()))?;
        return Ok(match outcome {
            HardStopOutcome::Stopped => format!("hard-stopped {id}"),
            HardStopOutcome::AlreadyTerminal(status) => format!("{id} already {status}"),
        });
    }

    let (id, run_dir, record) = load_run(global, fragment)?;
    if record.status != "running" {
        return Ok(format!("{id} already {}", record.status));
    }
    OperatorQueue::new(&run_dir)
        .request_stop()
        .with_context(|| format!("queue a stop under {}", run_dir.join("steering").display()))?;
    Ok(format!("requested graceful stop of {id}"))
}

async fn stop_cmd(fragment: &str, now: bool) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let fragment = fragment.to_string();
    // The hard stop sleeps through a SIGTERM grace; keep it off the runtime.
    let line = tokio::task::spawn_blocking(move || stop(&global, &fragment, now))
        .await
        .context("the stop task did not finish")??;
    println!("{line}");
    Ok(())
}

// ---- `attach` ---------------------------------------------------------------

/// How often `attach` looks at the run again. Pure filesystem polling, at the
/// cadence `session attach` uses.
const ATTACH_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long `attach` keeps looking, once the record has gone terminal, for the
/// run's own `run_stopped` event. A run that finishes on its own writes that
/// event before it finalizes the record, but `finalize_failed` (the reaper, a
/// hard stop) writes the record first, so the line can land just after.
const ATTACH_STOPPED_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Consecutive unreadable-record polls before `attach` gives up (5s). The record
/// is rewritten in place round by round, so a single bad read is a race with a
/// writer, not a missing run.
const ATTACH_MAX_RECORD_FAILURES: u32 = 50;

/// The complete lines a file has gained since the last [`LineTail::drain`]. A
/// line still being written (no newline yet) waits for the next call, and a
/// file that shrank (rewritten from the start) is read again from the top.
struct LineTail {
    path: std::path::PathBuf,
    offset: u64,
}

impl LineTail {
    fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
        }
    }

    fn drain(&mut self) -> Vec<String> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return Vec::new();
        };
        if len < self.offset {
            self.offset = 0;
        }
        if len <= self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return Vec::new();
        }
        let mut lines = Vec::new();
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            if !line.ends_with(b"\n") {
                break;
            }
            self.offset += line.len() as u64;
            let text = String::from_utf8_lossy(&line[..line.len() - 1]);
            if !text.trim().is_empty() {
                lines.push(text.into_owned());
            }
        }
        lines
    }
}

/// The lead's transcript for the round in progress, following the run from round
/// to round. The runner writes each round to its own `lead/transcript.r<N>.jsonl`.
struct LeadTail {
    dir: std::path::PathBuf,
    /// The round being followed, once there is one.
    round: Option<u32>,
    tailer: Option<crate::output::TranscriptTailer>,
}

impl LeadTail {
    fn new(lead_dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            dir: lead_dir.into(),
            round: None,
            tailer: None,
        }
    }

    fn path(&self, round: u32) -> std::path::PathBuf {
        self.dir.join(format!("transcript.r{round}.jsonl"))
    }

    /// The highest round that has a transcript yet.
    fn latest_round(&self) -> Option<u32> {
        std::fs::read_dir(&self.dir)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|name| {
                name.strip_prefix("transcript.r")?
                    .strip_suffix(".jsonl")?
                    .parse::<u32>()
                    .ok()
            })
            .max()
    }

    /// Everything new, as `(round, event)` in order. The first call starts at the
    /// latest round's first line (a round in progress is shown whole). Once a
    /// later round has a transcript the one being followed is finished, so its
    /// last lines are drained before moving on, and every round in between is
    /// read through, never skipped.
    fn drain(&mut self) -> Vec<(u32, rupu_transcript::Event)> {
        // Listed BEFORE the drain: a round that already has a successor is
        // complete, so draining it now cannot miss its tail.
        let latest = self.latest_round();
        let mut out = Vec::new();
        if let (Some(round), Some(tailer)) = (self.round, self.tailer.as_mut()) {
            out.extend(tailer.drain().into_iter().map(|e| (round, e)));
        }
        let Some(latest) = latest else {
            return out;
        };
        let next = self.round.map_or(latest, |r| r + 1);
        for round in next..=latest {
            let mut tailer = crate::output::TranscriptTailer::new(self.path(round));
            out.extend(tailer.drain().into_iter().map(|e| (round, e)));
            self.round = Some(round);
            self.tailer = Some(tailer);
        }
        out
    }
}

/// The first line of `text`, cut to a length one terminal line can hold.
fn snippet(text: &str) -> String {
    const MAX: usize = 160;
    let first = text.lines().next().unwrap_or("").trim();
    let mut cut: String = first.chars().take(MAX).collect();
    if cut.len() < first.len() || text.lines().nth(1).is_some() {
        cut.push('…');
    }
    cut
}

/// One `events.jsonl` line, as a line of text. A kind this does not know (a
/// newer writer's) is shown as written.
fn event_text(raw: &str, parsed: Option<&serde_json::Value>) -> String {
    let Some(v) = parsed else {
        return raw.to_string();
    };
    let s = |key: &str| v.get(key).and_then(|x| x.as_str());
    let n = |key: &str| v.get(key).and_then(|x| x.as_u64());
    match s("kind") {
        Some("run_started") => format!(
            "run started: {} ({} goal(s))",
            s("name").unwrap_or("?"),
            n("goals").unwrap_or(0)
        ),
        Some("round") => format!(
            "round {} finished: {}  budget {}  goals {}/{}  steering {}{}",
            n("round").unwrap_or(0),
            s("outcome").unwrap_or("?"),
            s("budget").unwrap_or("?"),
            n("goals_met").unwrap_or(0),
            n("goals_total").unwrap_or(0),
            n("steering").unwrap_or(0),
            s("error")
                .map(|e| format!("  error: {e}"))
                .unwrap_or_default(),
        ),
        Some("run_stopped") => format!(
            "run stopped: {}{}",
            s("stop_reason").unwrap_or("?"),
            s("detail")
                .map(|d| format!("  ({})", snippet(d)))
                .unwrap_or_default()
        ),
        _ => raw.to_string(),
    }
}

/// One lead transcript event, as a line of text; `None` for the many that are
/// bookkeeping (turn markers, usage, audits, flows).
fn transcript_text(event: &rupu_transcript::Event) -> Option<String> {
    use rupu_transcript::Event;
    Some(match event {
        Event::UserMessage { content } => format!("user: {}", snippet(content)),
        Event::AssistantMessage { content, .. } => format!("assistant: {}", snippet(content)),
        Event::ToolCall { tool, input, .. } => {
            format!("tool {tool}: {}", snippet(&input.to_string()))
        }
        Event::ToolResult {
            output,
            error,
            duration_ms,
            ..
        } => match error {
            Some(e) => format!("tool error ({duration_ms}ms): {}", snippet(e)),
            None => format!("tool result ({duration_ms}ms): {}", snippet(output)),
        },
        Event::RunComplete { status, error, .. } => {
            let status = format!("{status:?}").to_lowercase();
            let why = error
                .as_deref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            format!("round ended: {status}{why}")
        }
        _ => return None,
    })
}

/// The closing line: the run's id and where it stands.
fn attach_footer(id: &str, record: &AgentiflowRecord) -> String {
    format!(
        "{id} {}{}",
        record.status,
        record
            .stop_reason
            .as_deref()
            .map(|s| format!("  (stopped: {s})"))
            .unwrap_or_default()
    )
}

/// What to tell an operator watching a run whose coordinator is gone: nothing
/// else will end the run until the orphan sweep records it as failed.
fn orphan_notice(record: &AgentiflowRecord) -> Option<String> {
    let pid = record.runner_pid?;
    (!rupu_agentiflow::pid_is_running(pid)).then(|| {
        format!(
            "coordinator pid {pid} is not running; the run is orphaned and stays `running` until \
             `rupu agentiflow serve` (or `rupu cp serve`) records it as failed"
        )
    })
}

/// Print what a run has recorded since the last call: its event log, then its
/// lead's transcript. Returns whether a `run_stopped` event was among them.
fn print_new(
    events: &mut LineTail,
    lead: &mut LeadTail,
    out: &mut impl std::io::Write,
) -> std::io::Result<bool> {
    let mut stopped = false;
    for raw in events.drain() {
        let parsed = serde_json::from_str::<serde_json::Value>(&raw).ok();
        stopped |= parsed
            .as_ref()
            .and_then(|v| v.get("kind"))
            .and_then(|k| k.as_str())
            == Some("run_stopped");
        writeln!(out, "[events]  {}", event_text(&raw, parsed.as_ref()))?;
    }
    for (round, event) in lead.drain() {
        if let Some(text) = transcript_text(&event) {
            writeln!(out, "[lead r{round}]  {text}")?;
        }
    }
    out.flush()?;
    Ok(stopped)
}

/// Watch the run in `run_dir`: see the module-level `Attach` docs. With `follow`
/// it returns once the run is over (its record is no longer `running` and its
/// `run_stopped` event, or the grace for it, has been printed); without, after
/// one look.
fn attach_run(
    run_dir: &Path,
    id: &str,
    follow: bool,
    poll: std::time::Duration,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    let mut events = LineTail::new(run_dir.join("events.jsonl"));
    let mut lead = LeadTail::new(run_dir.join("lead"));
    let mut saw_stopped = false;
    let mut over_since: Option<std::time::Instant> = None;
    let mut warned_orphan = false;
    let mut failures = 0u32;
    loop {
        // The record BEFORE the log: a run that finishes on its own writes its
        // events first, so a terminal record read now means the drain below
        // sees them all.
        let record = AgentiflowRecord::read(run_dir);
        saw_stopped |= print_new(&mut events, &mut lead, out)?;
        let record = match record {
            Ok(record) => {
                failures = 0;
                record
            }
            Err(e) => {
                failures += 1;
                if !follow || failures >= ATTACH_MAX_RECORD_FAILURES {
                    return Err(anyhow::Error::new(e).context(format!(
                        "read {}",
                        run_dir.join("agentiflow.json").display()
                    )));
                }
                std::thread::sleep(poll);
                continue;
            }
        };
        if !follow {
            writeln!(out, "{}", attach_footer(id, &record))?;
            return Ok(());
        }
        if record.status != "running" {
            let since = *over_since.get_or_insert_with(std::time::Instant::now);
            if saw_stopped || since.elapsed() >= ATTACH_STOPPED_GRACE {
                writeln!(out, "{}", attach_footer(id, &record))?;
                return Ok(());
            }
        } else if !warned_orphan {
            if let Some(notice) = orphan_notice(&record) {
                warned_orphan = true;
                writeln!(out, "[note]  {notice}")?;
                out.flush()?;
            }
        }
        std::thread::sleep(poll);
    }
}

async fn attach_cmd(fragment: &str, follow: bool) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    // Resolved up front, so an unknown id fails the way `status` / `stop` do.
    let (id, run_dir, _) = load_run(&global, fragment)?;
    // A poll loop of blocking reads and sleeps: off the async runtime, as
    // `session attach` does.
    tokio::task::spawn_blocking(move || {
        attach_run(
            &run_dir,
            &id,
            follow,
            ATTACH_POLL,
            &mut std::io::stdout().lock(),
        )
    })
    .await
    .context("the attach task did not finish")?
}

/// What `agentiflow serve` does for a given `[agentiflow]` config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServePlan {
    /// `serve_enabled = false`.
    Disabled,
    /// Serving, but the reaper (the only duty `serve` has) is off: a loop that
    /// does nothing is a silent no-op, so say so and exit instead.
    NothingToDo,
    /// Sweep every this-many seconds.
    Reap { interval_secs: u64 },
}

fn serve_plan(cfg: &rupu_config::AgentiflowConfig) -> ServePlan {
    if !cfg.serve_enabled {
        ServePlan::Disabled
    } else if !cfg.reaper_enabled {
        ServePlan::NothingToDo
    } else {
        // `interval` panics on a zero period.
        ServePlan::Reap {
            interval_secs: cfg.serve_interval_secs.max(1),
        }
    }
}

/// `rupu agentiflow serve`: sweep for orphaned runs on a timer until SIGTERM /
/// Ctrl-C. Host-level, so it reads the global config only (as `cp serve` does).
///
/// This command is left out of `lib.rs`'s process-wide SIGTERM handler (which
/// would kill the process, mid-sweep, by the signal): it takes SIGTERM itself,
/// through [`shutdown_signal`], so a signal ends the loop and the process exits
/// 0 through `main`'s normal drain.
async fn serve_cmd() -> anyhow::Result<()> {
    // Registered before anything else, so no signal reaches the default
    // disposition once the command is underway.
    let shutdown = shutdown_signal()?;
    let global = paths::global_dir()?;
    let global_cfg = global.join("config.toml");
    let cfg = rupu_config::layer_files_locked(rupu_config::LayerPaths::global_only(&global_cfg))?;
    match serve_plan(&cfg.agentiflow) {
        ServePlan::Disabled => println!("agentiflow serve: disabled by config"),
        ServePlan::NothingToDo => {
            println!("agentiflow serve: nothing to do (the reaper is disabled by config)")
        }
        ServePlan::Reap { interval_secs } => {
            println!("agentiflow serve: reaping orphans every {interval_secs}s");
            serve_loop(
                &global,
                std::time::Duration::from_secs(interval_secs),
                shutdown,
                // The same channel as the startup line: the default log filter
                // is `warn`, so a tracing line would leave an operator watching
                // this process with no sign that it reaped anything.
                |id| println!("{}", reap_line(id)),
            )
            .await;
        }
    }
    Ok(())
}

/// What `serve` prints for one run it reaped.
fn reap_line(id: &str) -> String {
    format!("agentiflow serve: reaped orphaned run {id}")
}

/// Resolves on SIGTERM or SIGINT. Both handlers are installed when this is
/// CALLED (not on first poll), and a signal that arrives before the first poll
/// is held, so there is no window in which one takes its default disposition.
#[cfg(unix)]
fn shutdown_signal() -> anyhow::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).context("listen for SIGTERM")?;
    let mut int = signal(SignalKind::interrupt()).context("listen for SIGINT")?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    })
}

/// Off unix there is no SIGTERM: Ctrl-C only.
#[cfg(not(unix))]
fn shutdown_signal() -> anyhow::Result<impl std::future::Future<Output = ()>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

/// Sweep immediately, then every `interval`, until `shutdown` resolves, calling
/// `on_reap` with the id of each run a sweep reaped. A sweep in progress
/// finishes before the loop looks at `shutdown` again, so a signal never
/// abandons a run half-reaped.
async fn serve_loop(
    global: &Path,
    interval: std::time::Duration,
    shutdown: impl std::future::Future<Output = ()>,
    mut on_reap: impl FnMut(&str),
) {
    let mut ticker = tokio::time::interval(interval);
    // A sweep can outlast the interval (it winds units down); do not queue up
    // a burst of catch-up sweeps behind it.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(shutdown);
    loop {
        // `biased`, shutdown first: a signal wins over a tick that is ready at
        // the same moment (including the immediate first one), and the signal
        // future is polled before the ticker on every pass.
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            _ = ticker.tick() => {}
        }
        for id in reap_orphans(global).await.reaped {
            on_reap(&id);
        }
    }
}

/// One orphan sweep, off the async runtime (the reaper blocks on file IO and,
/// for a run with live units, on their SIGTERM grace): orphaned agentiflows,
/// then every run's process children whose launching process died
/// (`children.jsonl`, W7). Returns the agentiflows it reaped;
/// reporting that is the caller's (`serve` prints it, `cp serve` logs it). A
/// sweep that did not finish is logged and reads as one that reaped nothing:
/// nothing here can fail the caller. Shared by `agentiflow serve` and `cp
/// serve`'s sweep tick.
pub(crate) async fn reap_orphans(global: &Path) -> ReapSummary {
    let global = global.to_path_buf();
    match tokio::task::spawn_blocking(move || {
        let flows = rupu_agentiflow::reap_orphaned_agentiflows(&global, Utc::now());
        let children =
            rupu_launch::reaper::reap_orphaned_children(&global, rupu_launch::TERM_GRACE);
        for (dir, handle) in &children.reaped {
            tracing::info!(run = %dir.display(), %handle, "stopped an orphaned child run");
        }
        flows
    })
    .await
    {
        Ok(summary) => summary,
        Err(e) => {
            tracing::warn!(error = %e, "the agentiflow orphan sweep did not finish");
            ReapSummary::default()
        }
    }
}

#[derive(Serialize)]
struct GoalRow {
    id: String,
    met: bool,
    current: u64,
    target: u64,
    detail: String,
}

#[derive(Serialize)]
struct CoverageRow {
    met: bool,
    fraction: f64,
}

/// `--format json` for `agentiflow run`.
#[derive(Serialize)]
struct RunReport {
    kind: &'static str,
    version: u8,
    id: String,
    name: String,
    run_dir: String,
    /// The stable code persisted in `agentiflow.json` (`goals_met`,
    /// `budget_exhausted:<dimension>`, ...); `null` if the record could not be
    /// read back.
    stop_reason: Option<String>,
    /// The same stop, as prose.
    stop: String,
    rounds: u32,
    goals: Vec<GoalRow>,
    coverage: Option<CoverageRow>,
    summary: String,
}

impl RunReport {
    fn new(
        id: &str,
        name: &str,
        run_dir: &Path,
        stop_reason: Option<String>,
        outcome: &EnvelopeOutcome,
    ) -> Self {
        Self {
            kind: "agentiflow_run",
            version: 1,
            id: id.to_string(),
            name: name.to_string(),
            run_dir: run_dir.display().to_string(),
            stop_reason,
            stop: outcome.stop.to_string(),
            rounds: outcome.rounds,
            goals: outcome
                .goals
                .iter()
                .map(|g| GoalRow {
                    id: g.id.clone(),
                    met: g.met,
                    current: g.current,
                    target: g.target,
                    detail: g.detail.clone(),
                })
                .collect(),
            coverage: outcome.coverage.as_ref().map(|c| CoverageRow {
                met: c.met,
                fraction: c.fraction,
            }),
            summary: outcome.summary.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn serve_plan_follows_the_agentiflow_config() {
        use rupu_config::AgentiflowConfig;
        let cfg = |serve_enabled, serve_interval_secs, reaper_enabled| AgentiflowConfig {
            serve_enabled,
            serve_interval_secs,
            reaper_enabled,
        };
        assert_eq!(
            serve_plan(&AgentiflowConfig::default()),
            ServePlan::Reap { interval_secs: 60 }
        );
        assert_eq!(serve_plan(&cfg(false, 60, true)), ServePlan::Disabled);
        assert_eq!(serve_plan(&cfg(false, 60, false)), ServePlan::Disabled);
        assert_eq!(serve_plan(&cfg(true, 60, false)), ServePlan::NothingToDo);
        assert_eq!(
            serve_plan(&cfg(true, 30, true)),
            ServePlan::Reap { interval_secs: 30 }
        );
        // A zero interval would panic `tokio::time::interval`.
        assert_eq!(
            serve_plan(&cfg(true, 0, true)),
            ServePlan::Reap { interval_secs: 1 }
        );
    }

    #[tokio::test]
    async fn serve_loop_stays_up_until_shutdown_and_then_returns() {
        // Liveness and shutdown only; the reap itself is the next test, and
        // the real-process e2e is Task 8's.
        let tmp = tempfile::TempDir::new().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let global = tmp.path().to_path_buf();
        let task = tokio::spawn(async move {
            serve_loop(
                &global,
                std::time::Duration::from_millis(10),
                async {
                    let _ = rx.await;
                },
                |_| {},
            )
            .await;
        });
        // Let it tick a few times over a global with no runs, then stop it.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(!task.is_finished(), "the loop must keep running");
        tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the loop exits promptly on shutdown")
            .expect("the loop did not panic");
    }

    #[tokio::test]
    async fn serve_loop_reports_each_run_it_reaps_and_a_signal_ends_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        // A coordinator that has exited: a pid that is not running.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let run_dir = agentiflow_dir(tmp.path()).join("af_orphan");
        AgentiflowRecord {
            id: "af_orphan".into(),
            name: "acme".into(),
            engagement_profiles: vec!["code".into()],
            trigger: rupu_runtime::RunTriggerSource::Agentiflow,
            status: "running".into(),
            stop_reason: None,
            rounds: 0,
            goals: Vec::new(),
            started_at: chrono::Utc::now(),
            ended_at: None,
            codename: None,
            spent_usd: None,
            spent_tokens: 0,
            runner_pid: Some(dead_pid),
        }
        .write(&run_dir)
        .unwrap();

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let reaped = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&reaped);
        let global = tmp.path().to_path_buf();
        let task = tokio::spawn(async move {
            serve_loop(
                &global,
                std::time::Duration::from_millis(10),
                async {
                    let _ = rx.await;
                },
                move |id| seen.lock().unwrap().push(id.to_string()),
            )
            .await;
        });
        // The startup sweep reaps it; later sweeps find nothing to report.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while reaped.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the orphan is reaped and reported");
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the loop exits on shutdown")
            .expect("the loop did not panic");

        assert_eq!(*reaped.lock().unwrap(), vec!["af_orphan".to_string()]);
        assert_eq!(
            reap_line("af_orphan"),
            "agentiflow serve: reaped orphaned run af_orphan"
        );
        let after = AgentiflowRecord::read(&run_dir).unwrap();
        assert_eq!(after.status, "failed");
        assert!(after
            .stop_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("orphaned: coordinator pid")));
    }

    #[test]
    fn a_panicked_run_is_closed_out_as_failed_but_a_finished_one_is_left_alone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let record = |status: &str| AgentiflowRecord {
            id: "af_x".into(),
            name: "acme".into(),
            engagement_profiles: vec!["code".into()],
            trigger: rupu_runtime::RunTriggerSource::Agentiflow,
            status: status.into(),
            stop_reason: None,
            rounds: 0,
            goals: Vec::new(),
            started_at: chrono::Utc::now(),
            ended_at: None,
            codename: None,
            spent_usd: None,
            spent_tokens: 0,
            runner_pid: None,
        };

        let mut running = record("running");
        running.runner_pid = Some(4321);
        running.write(tmp.path()).unwrap();
        mark_failed(tmp.path(), "boom");
        let after = AgentiflowRecord::read(tmp.path()).unwrap();
        assert_eq!(after.status, "failed");
        assert_eq!(after.runner_pid, None, "a closed-out run owns no pid");
        assert_eq!(after.stop_reason.as_deref(), Some("error: boom"));
        assert!(after.ended_at.is_some());

        let mut done = record("completed");
        done.stop_reason = Some("goals_met".into());
        done.write(tmp.path()).unwrap();
        mark_failed(tmp.path(), "boom");
        let after = AgentiflowRecord::read(tmp.path()).unwrap();
        assert_eq!(after.status, "completed");
        assert_eq!(after.stop_reason.as_deref(), Some("goals_met"));
    }

    #[test]
    fn run_takes_a_definition_name_and_only_table_or_json() {
        let action = parse(["rupu", "agentiflow", "run", "acme"]);
        match &action {
            Action::Run {
                def,
                detach,
                run_id,
                global_definition_only,
            } => {
                assert!(!global_definition_only);
                assert_eq!(def, "acme");
                assert!(!detach, "foreground unless asked");
                assert_eq!(run_id, &None);
            }
            other => panic!("expected `run`, got {other:?}"),
        }
        assert!(ensure_output_format(&action, OutputFormat::Json).is_ok());
        assert!(ensure_output_format(&action, OutputFormat::Csv).is_err());
    }

    #[test]
    fn run_detach_and_the_hidden_run_id_parse_but_never_together() {
        use clap::Parser;
        let detached = parse(["rupu", "agentiflow", "run", "acme", "--detach"]);
        assert!(matches!(
            detached,
            Action::Run {
                detach: true,
                run_id: None,
                ..
            }
        ));

        let child = parse(["rupu", "agentiflow", "run", "--run-id", "af_01X", "acme"]);
        match child {
            Action::Run { run_id, detach, .. } => {
                assert_eq!(run_id.as_deref(), Some("af_01X"));
                assert!(!detach);
            }
            other => panic!("expected `run`, got {other:?}"),
        }

        assert!(crate::Cli::try_parse_from([
            "rupu",
            "agentiflow",
            "run",
            "acme",
            "--detach",
            "--run-id",
            "af_01X"
        ])
        .is_err());
    }

    #[test]
    fn the_run_id_flag_is_hidden_from_help() {
        use clap::CommandFactory;
        let mut cmd = crate::Cli::command();
        let run = cmd
            .find_subcommand_mut("agentiflow")
            .and_then(|a| a.find_subcommand_mut("run"))
            .expect("agentiflow run");
        let help = run.render_long_help().to_string();
        assert!(help.contains("--detach"), "{help}");
        assert!(!help.contains("--run-id"), "{help}");
        assert!(!help.contains("--global-definition-only"), "{help}");
    }

    #[test]
    fn the_detached_global_pin_parses_and_survives_reexec() {
        let mut argv = vec!["rupu".to_owned()];
        argv.extend(
            detached_argv("acme", "af_01X", true)
                .to_args()
                .iter()
                .map(|a| a.to_string_lossy().into_owned()),
        );
        assert!(
            matches!(parse_vec(argv), Action::Run { def, detach: false, run_id: Some(id), global_definition_only: true } if def == "acme" && id == "af_01X")
        );
        assert!(matches!(
            parse([
                "rupu",
                "agentiflow",
                "run",
                "acme",
                "--detach",
                "--global-definition-only"
            ]),
            Action::Run {
                detach: true,
                global_definition_only: true,
                ..
            }
        ));
    }

    #[test]
    fn pinned_definition_uses_custom_home_without_project_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("custom-runtime-home");
        let project = tmp.path().join("project/.rupu");
        write(&global.join("agentiflows/acme.yaml"), DEF_YAML);
        write(&project.join("agentiflows/acme.yaml"), "name: [\n");
        let (path, def) = locate_run_definition(&global, Some(&project), "acme", true).unwrap();
        assert_eq!(path, global.join("agentiflows/acme.yaml"));
        assert_eq!(def.name, "acme");
        // Default CLI resolution still honors project shadowing (even invalid
        // project YAML), while a pin never silently reads that source.
        assert!(matches!(
            locate_run_definition(&global, Some(&project), "acme", false),
            Err(rupu_agentiflow::DefLookupError::Unloadable { .. })
        ));
        std::fs::remove_file(global.join("agentiflows/acme.yaml")).unwrap();
        write(&project.join("agentiflows/acme.yaml"), DEF_YAML);
        assert!(matches!(
            locate_run_definition(&global, Some(&project), "acme", true),
            Err(rupu_agentiflow::DefLookupError::NotFound { .. })
        ));
        write(&global.join("agentiflows/acme.yaml"), "name: [\n");
        assert!(matches!(
            locate_run_definition(&global, Some(&project), "acme", true),
            Err(rupu_agentiflow::DefLookupError::Unloadable { .. })
        ));
        assert!(matches!(
            locate_run_definition(&global, Some(&project), "../acme", true),
            Err(rupu_agentiflow::DefLookupError::InvalidName(_))
        ));
    }

    #[test]
    fn the_detached_child_runs_the_foreground_path_under_the_parents_id() {
        let argv: Vec<String> = detached_argv("acme", "af_01X", false)
            .to_args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            ["agentiflow", "run", "--run-id", "af_01X", "--", "acme"]
        );
        // It parses as the plain foreground `run` carrying that id: no
        // `--detach`, so it does not detach again.
        let mut full = vec!["rupu".to_string()];
        full.extend(argv);
        match parse_vec(full) {
            Action::Run {
                def,
                detach,
                run_id,
                global_definition_only,
            } => {
                assert!(!global_definition_only);
                assert_eq!(def, "acme");
                assert!(!detach);
                assert_eq!(run_id.as_deref(), Some("af_01X"));
            }
            other => panic!("expected `run`, got {other:?}"),
        }
        // A definition name that looks like a flag stays a name.
        let mut full = vec!["rupu".to_string()];
        full.extend(
            detached_argv("-x", "af_01X", false)
                .to_args()
                .iter()
                .map(|a| a.to_string_lossy().into_owned()),
        );
        assert!(matches!(parse_vec(full), Action::Run { def, .. } if def == "-x"));
    }

    // ---- the startup handshake ------------------------------------------------

    fn spawn(program: &str, args: &[&str]) -> std::process::Child {
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    /// The state `ps` reports for `pid`, or `None` once it is gone.
    fn ps_state(pid: &str) -> Option<String> {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!state.is_empty()).then_some(state)
    }

    /// A caller that stops waiting (a client that hung up mid-launch) still
    /// leaves the child reaped when it ends, never a zombie.
    #[tokio::test]
    async fn a_dropped_start_still_reaps_its_child() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pid_file = tmp.path().join("pid");
        // `exec_ready_script`: no ETXTBSY from a test thread forking mid-write.
        let exe = crate::test_support::exec_ready_script(
            &tmp.path().join("fake-rupu"),
            &format!("echo $$ > {}\nsleep 0.3\n", pid_file.display()),
        );
        let global = tmp.path().join("home");
        let start = start_detached(&exe, "acme", "af_01DROP", &global, None, false);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), start)
                .await
                .is_err(),
            "the start is still waiting when it is dropped"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pid = loop {
            match std::fs::read_to_string(&pid_file) {
                Ok(p) if p.ends_with('\n') => break p,
                _ => {
                    assert!(std::time::Instant::now() < deadline, "the child never ran");
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
        };
        let pid = pid.trim();
        while let Some(state) = ps_state(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "child {pid} was never reaped (state {state})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_child_that_exits_without_a_record_failed_to_start() {
        let run_dir = tempfile::TempDir::new().unwrap();
        let mut child = spawn("sh", &["-c", "exit 3"]);
        let startup = await_startup(
            &mut child,
            run_dir.path(),
            std::time::Duration::from_secs(20),
        )
        .await
        .unwrap();
        match startup {
            Startup::Exited(status) => assert_eq!(status.code(), Some(3)),
            other => panic!("expected `Exited`, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_child_that_writes_its_record_has_started_even_while_it_keeps_running() {
        let run_dir = tempfile::TempDir::new().unwrap();
        let mut child = spawn("sleep", &["30"]);
        let record = run_dir.path().join("agentiflow.json");
        let writer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            std::fs::write(record, "{}").unwrap();
        });
        let startup = await_startup(
            &mut child,
            run_dir.path(),
            std::time::Duration::from_secs(20),
        )
        .await
        .unwrap();
        writer.await.unwrap();
        assert!(matches!(startup, Startup::Started), "{startup:?}");
        assert!(
            child.try_wait().unwrap().is_none(),
            "the handshake must leave the child running"
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn a_child_that_neither_writes_nor_exits_is_pending_not_failed() {
        let run_dir = tempfile::TempDir::new().unwrap();
        let mut child = spawn("sleep", &["30"]);
        let startup = await_startup(
            &mut child,
            run_dir.path(),
            std::time::Duration::from_millis(200),
        )
        .await
        .unwrap();
        assert!(matches!(startup, Startup::Pending), "{startup:?}");
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn the_log_tail_is_what_the_child_last_said() {
        let tmp = tempfile::TempDir::new().unwrap();
        let log = tmp.path().join("detach.log");
        assert!(log_tail(&log).contains("could not be read"));
        std::fs::write(&log, "  \n").unwrap();
        assert_eq!(log_tail(&log), "(it printed nothing)");
        std::fs::write(&log, "error: no credential\n").unwrap();
        assert_eq!(log_tail(&log), "error: no credential");
        // A long log keeps its end, where the error is.
        std::fs::write(&log, format!("{}\nthe real error\n", "x".repeat(10_000))).unwrap();
        let tail = log_tail(&log);
        assert!(tail.ends_with("the real error"), "{tail}");
        assert!(tail.len() <= 4096, "{}", tail.len());
    }

    #[test]
    fn a_supplied_run_id_must_look_like_one_the_runner_mints() {
        assert!(validate_run_id(&new_run_id()).is_ok());
        assert!(validate_run_id("af_01HZZ_x9").is_ok());
        for bad in ["", "af_", "01HZZ", "af_../x", "af_a/b", "af_a b", "../af_x"] {
            assert!(validate_run_id(bad).is_err(), "{bad:?} accepted");
        }
    }

    fn parse<const N: usize>(argv: [&str; N]) -> Action {
        parse_vec(argv.iter().map(|s| s.to_string()).collect())
    }

    fn parse_vec(argv: Vec<String>) -> Action {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from(argv).unwrap();
        let crate::Cmd::Agentiflow { action } = cli.command else {
            panic!("expected Cmd::Agentiflow");
        };
        action
    }

    #[test]
    fn list_and_status_parse_and_gate_their_formats() {
        let list = parse(["rupu", "agentiflow", "list"]);
        assert!(matches!(list, Action::List));
        for ok in [OutputFormat::Table, OutputFormat::Json, OutputFormat::Csv] {
            assert!(ensure_output_format(&list, ok).is_ok(), "{ok:?}");
        }
        assert!(ensure_output_format(&list, OutputFormat::Jsonl).is_err());

        let status = parse(["rupu", "agentiflow", "status", "af_01ABC"]);
        match &status {
            Action::Status { id } => assert_eq!(id, "af_01ABC"),
            other => panic!("expected `status`, got {other:?}"),
        }
        assert!(ensure_output_format(&status, OutputFormat::Json).is_ok());
        assert!(ensure_output_format(&status, OutputFormat::Csv).is_err());
    }

    #[test]
    fn the_sigterm_grace_for_coordinators_and_units_outlasts_the_credential_drain() {
        // `stop --now` and the orphan sweep SIGTERM a coordinator or a unit,
        // whose handler waits for credential writes (`exit`'s drain, then its
        // stderr lines) before it dies; a SIGKILL inside that wait would lose a
        // rotated OAuth refresh token.
        let wait = crate::exit::CREDENTIAL_WRITE_DRAIN + 3 * crate::exit::SIGTERM_STDERR_GRACE;
        let grace = rupu_agentiflow::HardStopGrace::default();
        assert!(
            grace.coordinator > wait,
            "coordinator grace {:?} <= handler wait {wait:?}",
            grace.coordinator
        );
        assert!(
            grace.units > wait,
            "unit grace {:?} <= handler wait {wait:?}",
            grace.units
        );
    }

    #[test]
    fn send_and_stop_parse_and_take_only_the_table_format() {
        let send = parse(["rupu", "agentiflow", "send", "af_01ABC", "look at auth"]);
        match &send {
            Action::Send { id, message, now } => {
                assert_eq!(id, "af_01ABC");
                assert_eq!(message, "look at auth");
                assert!(!now);
            }
            other => panic!("expected `send`, got {other:?}"),
        }
        assert!(ensure_output_format(&send, OutputFormat::Table).is_ok());
        assert!(ensure_output_format(&send, OutputFormat::Json).is_err());

        let send_now = parse(["rupu", "agentiflow", "send", "01ABC", "hi", "--now"]);
        assert!(matches!(send_now, Action::Send { now: true, .. }));

        let stop = parse(["rupu", "agentiflow", "stop", "af_01ABC"]);
        assert!(matches!(&stop, Action::Stop { now: false, .. }));
        assert!(ensure_output_format(&stop, OutputFormat::Json).is_err());
        let stop_now = parse(["rupu", "agentiflow", "stop", "af_01ABC", "--now"]);
        assert!(matches!(stop_now, Action::Stop { now: true, .. }));
    }

    // ---- attach --------------------------------------------------------------

    #[test]
    fn attach_follows_by_default_and_no_follow_or_once_turns_that_off() {
        let followed = parse(["rupu", "agentiflow", "attach", "af_01ABC"]);
        match &followed {
            Action::Attach { id, follow } => {
                assert_eq!(id, "af_01ABC");
                assert!(follow, "attach follows the run unless told not to");
            }
            other => panic!("expected `attach`, got {other:?}"),
        }
        for flag in ["--no-follow", "--once"] {
            let one_shot = parse(["rupu", "agentiflow", "attach", "af_01ABC", flag]);
            assert!(
                matches!(one_shot, Action::Attach { follow: false, .. }),
                "{flag}"
            );
        }
        // A viewer: a table (plain text) command only.
        assert!(ensure_output_format(&followed, OutputFormat::Table).is_ok());
        assert!(ensure_output_format(&followed, OutputFormat::Json).is_err());
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_line_tail_returns_each_complete_line_once_and_waits_out_a_partial_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("events.jsonl");
        let mut tail = LineTail::new(&path);
        assert!(tail.drain().is_empty(), "a file that does not exist yet");

        append(&path, "one\ntwo\npart");
        assert_eq!(tail.drain(), ["one", "two"]);
        assert!(tail.drain().is_empty(), "nothing is returned twice");
        // The writer finishes the line (and adds a blank one).
        append(&path, "ial\n\nthree\n");
        assert_eq!(tail.drain(), ["partial", "three"]);

        // A file rewritten from the top (shorter than what was read) is read
        // from the top again.
        std::fs::write(&path, "fresh\n").unwrap();
        assert_eq!(tail.drain(), ["fresh"]);
    }

    fn transcript_line(event: &rupu_transcript::Event) -> String {
        format!("{}\n", serde_json::to_string(event).unwrap())
    }

    fn assistant(text: &str) -> rupu_transcript::Event {
        rupu_transcript::Event::AssistantMessage {
            content: text.into(),
            thinking: None,
        }
    }

    fn texts(drained: &[(u32, rupu_transcript::Event)]) -> Vec<(u32, String)> {
        drained
            .iter()
            .filter_map(|(r, e)| transcript_text(e).map(|t| (*r, t)))
            .collect()
    }

    #[test]
    fn a_lead_tail_starts_at_the_current_round_and_follows_the_rollover_without_skipping() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lead = tmp.path().join("lead");
        let r = |n: u32| lead.join(format!("transcript.r{n}.jsonl"));
        let mut tail = LeadTail::new(&lead);
        assert!(tail.drain().is_empty(), "no round has started");

        // Attached mid-run, at round 1: the earlier round is history, not shown.
        append(&r(0), &transcript_line(&assistant("round zero")));
        append(&r(1), &transcript_line(&assistant("one, first")));
        assert_eq!(texts(&tail.drain()), [(1, "assistant: one, first".into())]);

        // More of the same round arrives.
        append(&r(1), &transcript_line(&assistant("one, second")));
        assert_eq!(texts(&tail.drain()), [(1, "assistant: one, second".into())]);
        assert!(tail.drain().is_empty());

        // Round 1 writes its last line, then rounds 2 AND 3 both start before
        // the next look: round 1 is finished off, round 2 is read through, and
        // round 3 becomes the one followed.
        append(&r(1), &transcript_line(&assistant("one, last")));
        append(&r(2), &transcript_line(&assistant("two")));
        append(&r(3), &transcript_line(&assistant("three")));
        assert_eq!(
            texts(&tail.drain()),
            [
                (1, "assistant: one, last".into()),
                (2, "assistant: two".into()),
                (3, "assistant: three".into()),
            ]
        );
        append(&r(3), &transcript_line(&assistant("three, more")));
        assert_eq!(texts(&tail.drain()), [(3, "assistant: three, more".into())]);
    }

    #[test]
    fn events_and_transcript_events_read_as_one_line_each() {
        let line = |raw: &str| {
            let v = serde_json::from_str::<serde_json::Value>(raw).ok();
            event_text(raw, v.as_ref())
        };
        assert_eq!(
            line(r#"{"kind":"run_started","name":"acme","goals":2}"#),
            "run started: acme (2 goal(s))"
        );
        assert_eq!(
            line(
                r#"{"kind":"round","round":3,"outcome":"yielded","budget":"soft","goals_met":1,"goals_total":2,"steering":1}"#
            ),
            "round 3 finished: yielded  budget soft  goals 1/2  steering 1"
        );
        assert!(
            line(r#"{"kind":"round","round":4,"outcome":"error","error":"boom"}"#)
                .ends_with("error: boom")
        );
        assert_eq!(
            line(
                r#"{"kind":"run_stopped","stop_reason":"ceiling","detail":"round ceiling reached"}"#
            ),
            "run stopped: ceiling  (round ceiling reached)"
        );
        // A kind from a newer writer, and a line that is not JSON, come through as written.
        assert_eq!(line(r#"{"kind":"future"}"#), r#"{"kind":"future"}"#);
        assert_eq!(line("not json"), "not json");

        use rupu_transcript::Event;
        assert_eq!(
            transcript_text(&Event::UserMessage {
                content: "Operator messages this round:\n- focus on auth".into()
            })
            .unwrap(),
            "user: Operator messages this round:…"
        );
        assert_eq!(
            transcript_text(&Event::ToolCall {
                call_id: "c".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            })
            .unwrap(),
            r#"tool bash: {"command":"ls"}"#
        );
        assert_eq!(
            transcript_text(&Event::RunComplete {
                run_id: "r".into(),
                status: rupu_transcript::RunStatus::Aborted,
                total_tokens: 0,
                duration_ms: 0,
                error: Some("paused".into()),
                outcome: None,
            })
            .unwrap(),
            "round ended: aborted (paused)"
        );
        assert!(transcript_text(&Event::TurnStart { turn_idx: 0 }).is_none());
        // A long line is cut to fit one terminal line.
        let long = transcript_text(&assistant(&"x".repeat(500))).unwrap();
        assert!(long.chars().count() < 180, "{long}");
        assert!(long.ends_with('…'));
    }

    const FAST: std::time::Duration = std::time::Duration::from_millis(10);

    fn attached(run_dir: &Path, id: &str, follow: bool) -> (anyhow::Result<()>, String) {
        let mut out = Vec::new();
        let result = attach_run(run_dir, id, follow, FAST, &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn attaching_to_a_finished_run_prints_its_log_and_why_it_stopped_and_returns() {
        let tmp = seeded_global();
        let run_dir = agentiflow_dir(tmp.path()).join("af_01OLDER");
        append(
            &run_dir.join("events.jsonl"),
            concat!(
                "{\"kind\":\"run_started\",\"name\":\"acme\",\"goals\":2}\n",
                "{\"kind\":\"run_stopped\",\"stop_reason\":\"goals_met\",\"detail\":\"all met\"}\n",
            ),
        );
        append(
            &run_dir.join("lead/transcript.r0.jsonl"),
            &transcript_line(&assistant("all done")),
        );
        let started = std::time::Instant::now();
        let (result, out) = attached(&run_dir, "af_01OLDER", true);
        result.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "a finished run does not make attach wait"
        );
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            [
                "[events]  run started: acme (2 goal(s))",
                "[events]  run stopped: goals_met  (all met)",
                "[lead r0]  assistant: all done",
                "af_01OLDER completed  (stopped: goals_met)",
            ]
        );
    }

    #[test]
    fn attach_once_prints_what_there_is_and_returns_while_the_run_is_going() {
        let tmp = seeded_global();
        let run_dir = agentiflow_dir(tmp.path()).join("af_01NEWER");
        append(
            &run_dir.join("events.jsonl"),
            "{\"kind\":\"run_started\",\"name\":\"acme\",\"goals\":2}\n",
        );
        let (result, out) = attached(&run_dir, "af_01NEWER", false);
        result.unwrap();
        assert!(out.contains("[events]  run started: acme"), "{out}");
        assert_eq!(out.lines().last(), Some("af_01NEWER running"), "{out}");
    }

    #[test]
    fn attach_follows_a_run_until_its_record_goes_terminal_and_then_exits() {
        let tmp = seeded_global();
        let g = tmp.path().to_path_buf();
        let run_dir = agentiflow_dir(&g).join("af_01NEWER");
        append(
            &run_dir.join("events.jsonl"),
            "{\"kind\":\"run_started\",\"name\":\"acme\",\"goals\":2}\n",
        );
        // The run ends a moment later: its last round, its stop event, then
        // (as a run that finishes on its own does) the final record.
        let writer = {
            let (g, run_dir) = (g.clone(), run_dir.clone());
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(150));
                append(
                    &run_dir.join("lead/transcript.r0.jsonl"),
                    &transcript_line(&assistant("wrapping up")),
                );
                append(
                    &run_dir.join("events.jsonl"),
                    "{\"kind\":\"run_stopped\",\"stop_reason\":\"ceiling\",\"detail\":\"done\"}\n",
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
                edit_record(&g, "af_01NEWER", |r| {
                    r.status = "completed".into();
                    r.stop_reason = Some("ceiling".into());
                });
            })
        };
        let (result, out) = attached(&run_dir, "af_01NEWER", true);
        writer.join().unwrap();
        result.unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "[events]  run started: acme (2 goal(s))", "{out}");
        assert!(out.contains("[lead r0]  assistant: wrapping up"), "{out}");
        assert!(out.contains("run stopped: ceiling"), "{out}");
        assert_eq!(
            lines.last(),
            Some(&"af_01NEWER completed  (stopped: ceiling)"),
            "{out}"
        );
    }

    #[test]
    fn attach_to_a_run_with_an_unreadable_record_says_so_instead_of_hanging() {
        let tmp = tempfile::TempDir::new().unwrap();
        let run_dir = agentiflow_dir(tmp.path()).join("af_x");
        std::fs::create_dir_all(&run_dir).unwrap();
        // One look (`--no-follow`) fails at once.
        let (result, _) = attached(&run_dir, "af_x", false);
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("agentiflow.json"), "{msg}");
    }

    #[test]
    fn a_run_whose_coordinator_is_gone_is_called_out_while_attach_waits() {
        let tmp = seeded_global();
        let g = tmp.path();
        let record = AgentiflowRecord::read(&agentiflow_dir(g).join("af_01NEWER")).unwrap();
        assert!(orphan_notice(&record).is_none(), "no pid recorded");

        // A pid that is not running.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let mut orphaned = record.clone();
        orphaned.runner_pid = Some(dead);
        let notice = orphan_notice(&orphaned).expect("a dead coordinator is noticed");
        assert!(notice.contains(&format!("pid {dead}")), "{notice}");
        assert!(notice.contains("rupu agentiflow serve"), "{notice}");

        // This process is alive.
        let mut live = record;
        live.runner_pid = Some(std::process::id());
        assert!(orphan_notice(&live).is_none());
    }

    // ---- list / status over a seeded `<global>/agentiflows/` ----------------

    const DEF_YAML: &str = r#"
name: acme
description: Assess the in-scope services.
lead: lead
engagement_profiles: [code]
goals:
  - id: rce
    objective: "Find 3 verified RCE issues."
    target: { findings: { classification: "CWE-94" }, count_gte: 3, verified: true }
    required: true
  - id: recon
    objective: "Map the hosts."
    target: { asset: { kind: "network:host" }, count_gte: 5 }
    required: false
coverage:
  reach: 0.9
  depth: tested
budget:
  usd: 50
  wall_clock: "6h"
  rounds: 40
scope:
  authorized: true
  roots: []
pool:
  agents: [lead]
"#;

    fn goal(id: &str, met: bool, current: u64, target: u64) -> rupu_agentiflow::GoalStatus {
        rupu_agentiflow::GoalStatus {
            id: id.into(),
            met,
            current,
            target,
        }
    }

    fn seed(
        global: &Path,
        id: &str,
        name: &str,
        started_secs: i64,
        status: &str,
        stop: Option<&str>,
        goals: Vec<rupu_agentiflow::GoalStatus>,
    ) {
        use chrono::TimeZone as _;
        AgentiflowRecord {
            id: id.into(),
            name: name.into(),
            engagement_profiles: vec!["code".into()],
            trigger: rupu_runtime::RunTriggerSource::Agentiflow,
            status: status.into(),
            stop_reason: stop.map(str::to_string),
            rounds: 3,
            goals,
            started_at: chrono::Utc
                .timestamp_opt(1_800_000_000 + started_secs, 0)
                .unwrap(),
            ended_at: None,
            codename: None,
            spent_usd: None,
            spent_tokens: 0,
            runner_pid: None,
        }
        .write(&agentiflow_dir(global).join(id))
        .unwrap();
    }

    /// Two runs, the older one written FIRST; plus everything `list` must not
    /// mistake for a run.
    fn seeded_global() -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        let g = tmp.path();
        seed(
            g,
            "af_01OLDER",
            "acme",
            0,
            "completed",
            Some("goals_met"),
            vec![goal("rce", true, 3, 3), goal("recon", true, 5, 5)],
        );
        seed(
            g,
            "af_01NEWER",
            "acme",
            600,
            "running",
            None,
            vec![goal("rce", false, 1, 3), goal("recon", true, 5, 5)],
        );
        // A definition file beside the run directories: NOT a run.
        write(&agentiflow_dir(g).join("acme.yaml"), DEF_YAML);
        // An `af_` directory with no record (a run being laid out): skipped.
        std::fs::create_dir_all(agentiflow_dir(g).join("af_01NORECORD")).unwrap();
        // A directory that is not `af_`-prefixed, even with a valid record.
        seed(g, "scratch", "ignored", 900, "completed", None, vec![]);
        // An `af_`-named FILE: not a directory.
        write(&agentiflow_dir(g).join("af_01FILE"), "x");
        tmp
    }

    #[test]
    fn list_is_newest_first_and_ignores_definition_files_and_strays() {
        let tmp = seeded_global();
        let rows = list_rows(tmp.path());
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["af_01NEWER", "af_01OLDER"]);

        let newer = &rows[0];
        assert_eq!(newer.name, "acme");
        assert_eq!(newer.status, "running");
        assert_eq!(newer.stop_reason, None);
        assert_eq!(newer.rounds, 3);
        assert_eq!((newer.goals_met, newer.goals_total), (1, 2));
        let older = &rows[1];
        assert_eq!(older.stop_reason.as_deref(), Some("goals_met"));
        assert_eq!((older.goals_met, older.goals_total), (2, 2));
    }

    #[test]
    fn list_over_a_missing_or_empty_directory_is_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(list_rows(tmp.path()).is_empty());
        std::fs::create_dir_all(agentiflow_dir(tmp.path())).unwrap();
        assert!(list_rows(tmp.path()).is_empty());
    }

    #[test]
    fn list_table_names_each_run_and_json_carries_the_full_id() {
        let tmp = seeded_global();
        let rows = list_rows(tmp.path());
        let cfg = rupu_config::Config::default();
        let prefs = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, true, None, None, None);
        let table = render_list_table(&rows, &prefs);
        assert!(table.contains("acme"), "{table}");
        assert!(table.contains("goals_met"), "{table}");
        assert!(table.contains("1/2"), "{table}");
        assert!(table.contains("2 agentiflow runs"), "{table}");
        // The newest run is the first data row.
        let (newer, older) = (table.find("1/2").unwrap(), table.find("2/2").unwrap());
        assert!(newer < older, "{table}");
    }

    #[test]
    fn status_returns_the_one_runs_goals_budget_and_stop() {
        let tmp = seeded_global();
        let g = tmp.path();
        let run_dir = agentiflow_dir(g).join("af_01OLDER");
        write(&run_dir.join("agentiflow.yaml"), DEF_YAML);
        write(
            &run_dir.join("events.jsonl"),
            concat!(
                "{\"kind\":\"run_started\"}\n",
                "{\"kind\":\"round\",\"round\":0,\"budget\":\"ok\"}\n",
                "not json at all\n",
                "{\"kind\":\"round\",\"round\":1,\"budget\":\"soft\"}\n",
                "{\"kind\":\"run_stopped\",\"stop_reason\":\"goals_met\"}\n",
            ),
        );

        let status = load_status(g, "af_01OLDER").unwrap();
        assert_eq!(status.id, "af_01OLDER");
        assert_eq!(status.status, "completed");
        assert_eq!(status.stop_reason.as_deref(), Some("goals_met"));
        assert_eq!(status.rounds, 3);
        assert_eq!(status.goals.len(), 2);

        let rce = &status.goals[0];
        assert_eq!(
            (rce.id.as_str(), rce.met, rce.current, rce.target),
            ("rce", true, 3, 3)
        );
        assert_eq!(
            rce.objective.as_deref(),
            Some("Find 3 verified RCE issues.")
        );
        assert_eq!(rce.required, Some(true));
        let predicate = rce.predicate.as_deref().unwrap();
        assert!(predicate.contains("CWE-94"), "{predicate}");
        assert!(predicate.contains("count >= 3"), "{predicate}");
        assert!(predicate.contains("verified"), "{predicate}");
        assert_eq!(status.goals[1].required, Some(false));

        // The LAST round's budget state, skipping the unparseable line.
        assert_eq!(status.budget.state.as_deref(), Some("soft"));
        let caps = status.budget.caps.as_ref().unwrap();
        assert_eq!(caps.rounds, Some(40));
        assert_eq!(caps.wall_clock.as_deref(), Some("6h"));
        assert_eq!(status.coverage_target.as_ref().unwrap().reach, 0.9);

        let human = render_status(&status);
        assert!(human.contains("goals: 2/2 met"), "{human}");
        assert!(human.contains("stopped: goals_met"), "{human}");
        assert!(human.contains("budget: soft"), "{human}");
        assert!(human.contains("rounds 40"), "{human}");

        // The other run is not mixed in.
        let other = load_status(g, "af_01NEWER").unwrap();
        assert_eq!(other.status, "running");
        assert_eq!(other.stop_reason, None);
        assert!(!other.goals[0].met);
    }

    #[test]
    fn status_without_a_snapshot_or_event_log_still_reports_the_record() {
        let tmp = seeded_global();
        let status = load_status(tmp.path(), "af_01NEWER").unwrap();
        assert_eq!(status.goals.len(), 2);
        assert_eq!(status.goals[0].objective, None);
        assert_eq!(status.goals[0].predicate, None);
        assert_eq!(status.budget.state, None);
        assert!(status.budget.caps.is_none());
        assert!(status.coverage_target.is_none());
        let human = render_status(&status);
        assert!(human.contains("(no round recorded)"), "{human}");
    }

    // ---- status: spend ----------------------------------------------------

    /// Rewrite a seeded run's record with `edit` applied.
    fn edit_record(global: &Path, id: &str, edit: impl FnOnce(&mut AgentiflowRecord)) {
        let dir = agentiflow_dir(global).join(id);
        let mut record = AgentiflowRecord::read(&dir).unwrap();
        edit(&mut record);
        record.write(&dir).unwrap();
    }

    fn ledger_line(id: &str, input: u64, output: u64) -> String {
        ledger_line_for(id, "anthropic", "claude-sonnet-5-5", input, output)
    }

    fn ledger_line_for(id: &str, provider: &str, model: &str, input: u64, output: u64) -> String {
        let row = rupu_orchestrator::usage_ledger::LedgerRow {
            v: rupu_orchestrator::usage_ledger::LEDGER_VERSION,
            id: id.into(),
            at: chrono::Utc::now(),
            kind: rupu_orchestrator::usage_ledger::LedgerKind::Turn,
            step_id: None,
            unit_index: None,
            unit_key: None,
            agent_run_id: "ar_1".into(),
            parent_agent_run_id: None,
            transcript: std::path::PathBuf::from("/t/x.jsonl"),
            agent: "recon".into(),
            provider: provider.into(),
            model: model.into(),
            input_tokens: input,
            output_tokens: output,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            served_model: None,
            rollup: false,
        };
        format!("{}\n", serde_json::to_string(&row).unwrap())
    }

    #[test]
    fn status_shows_the_spend_the_record_carries() {
        let tmp = seeded_global();
        let g = tmp.path();
        // A run in flight: the spend as of its last finished round.
        edit_record(g, "af_01NEWER", |r| {
            r.spent_usd = Some(1.5);
            r.spent_tokens = 123_456;
        });
        // A ledger that disagrees must not override a record that has spend.
        write(
            &agentiflow_dir(g).join("af_01NEWER/usage.jsonl"),
            &ledger_line("01A", 1, 1),
        );

        let status = load_status(g, "af_01NEWER").unwrap();
        assert_eq!(status.budget.spent_usd, Some(1.5));
        assert_eq!(status.budget.spent_tokens, 123_456);
        let human = render_status(&status);
        assert!(human.contains("spent: $1.5000, 123456 tokens"), "{human}");

        // The JSON report carries both under `budget`.
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["budget"]["spent_usd"], 1.5, "{json}");
        assert_eq!(json["budget"]["spent_tokens"], 123_456, "{json}");
    }

    #[test]
    fn a_metered_zero_is_a_record_with_spend_not_one_without() {
        let tmp = seeded_global();
        let g = tmp.path();
        edit_record(g, "af_01OLDER", |r| {
            r.spent_usd = Some(0.0);
            r.spent_tokens = 0;
        });
        write(
            &agentiflow_dir(g).join("af_01OLDER/usage.jsonl"),
            &ledger_line("01A", 500, 50),
        );

        let status = load_status(g, "af_01OLDER").unwrap();
        assert_eq!(status.budget.spent_usd, Some(0.0));
        assert_eq!(status.budget.spent_tokens, 0, "the record is authoritative");
        assert!(render_status(&status).contains("spent: $0.0000, 0 tokens"));
    }

    #[test]
    fn status_prices_the_ledger_when_the_record_has_no_stamped_spend() {
        let tmp = seeded_global();
        let g = tmp.path();
        let run_dir = agentiflow_dir(g).join("af_01NEWER");
        // The lead's ledger...
        write(&run_dir.join("usage.jsonl"), &ledger_line("01A", 100, 10));
        // ...and one launched unit's, found through `units/<id>/`. A second
        // unit that never wrote a ledger adds nothing.
        write(&run_dir.join("units/run_u1/unit.json"), "{}");
        write(&run_dir.join("units/run_u2/unit.json"), "{}");
        write(
            &g.join("runs/run_u1/usage.jsonl"),
            &format!(
                "{}{}",
                ledger_line("01B", 200, 20),
                // The same row twice (a mirror replay) counts once.
                ledger_line("01B", 200, 20)
            ),
        );

        let status = load_status(g, "af_01NEWER").unwrap();
        // `claude-sonnet-5-5` is priced by the built-in table, so a record with
        // no stamped spend still shows a real usd figure through a long first
        // round — never a bare "usd n/a" over real token spend.
        let usd = status.budget.spent_usd.expect("priced from the ledger");
        assert!(usd > 0.0, "{usd}");
        assert_eq!(status.budget.spent_tokens, 100 + 10 + 200 + 20);
        let human = render_status(&status);
        assert!(!human.contains("usd n/a"), "{human}");
        assert!(human.contains(&format!("${usd:.4}")), "{human}");
    }

    #[test]
    fn status_warns_loudly_when_a_usd_cap_cannot_price_a_models_spend() {
        let tmp = seeded_global();
        let g = tmp.path();
        let run_dir = agentiflow_dir(g).join("af_01NEWER");
        // A declared usd cap (DEF_YAML sets `budget.usd: 50`)...
        write(&run_dir.join("agentiflow.yaml"), DEF_YAML);
        // ...and spend on a model nothing can price: the live-run shape, a unit
        // on `openai-oracle/gpt-5.6-cyber` (the built-in table keys that model
        // under `openai-codex`, so this account cannot price it).
        write(
            &run_dir.join("usage.jsonl"),
            &ledger_line_for(
                "01A",
                "openai-oracle",
                "gpt-5.6-cyber",
                3_000_000,
                1_000_000,
            ),
        );

        let status = load_status(g, "af_01NEWER").unwrap();
        assert_eq!(status.budget.spent_tokens, 4_000_000);
        assert_eq!(status.budget.spent_usd, Some(0.0), "nothing priced it");
        assert_eq!(status.budget.unpriced.len(), 1);
        assert_eq!(status.budget.unpriced[0].model, "gpt-5.6-cyber");

        let human = render_status(&status);
        // Loud, not a silent $0 under a live-looking cap.
        assert!(human.contains("under-counts"), "{human}");
        assert!(
            human.contains("openai-oracle/gpt-5.6-cyber (4000000 tokens)"),
            "{human}"
        );
        assert!(human.contains("[pricing."), "{human}");
        assert!(!human.contains("usd n/a"), "{human}");
    }

    #[test]
    fn status_with_no_spend_anywhere_reports_zero_tokens() {
        let tmp = seeded_global();
        let status = load_status(tmp.path(), "af_01NEWER").unwrap();
        assert_eq!(status.budget.spent_usd, None);
        assert_eq!(status.budget.spent_tokens, 0);
    }

    #[test]
    fn status_resolves_the_fragments_list_prints_and_refuses_the_rest() {
        let tmp = seeded_global();
        let g = tmp.path();
        // A unique suffix resolves.
        assert_eq!(load_status(g, "01OLDER").unwrap().id, "af_01OLDER");
        // Both runs share the `af_01` prefix: ambiguous, never a silent pick.
        let msg = load_status(g, "af_01").unwrap_err().to_string();
        assert!(msg.contains("more than one"), "{msg}");
        assert!(
            msg.contains("af_01NEWER") && msg.contains("af_01OLDER"),
            "{msg}"
        );
        // Unknown, and a path that could leave the directory, are not found.
        for bad in ["af_01MISSING", "../x", "acme.yaml", ""] {
            let msg = load_status(g, bad).unwrap_err().to_string();
            assert!(msg.contains("not found"), "{bad}: {msg}");
        }
    }

    #[test]
    fn status_of_a_run_with_an_unreadable_record_says_so() {
        let tmp = seeded_global();
        let msg = format!(
            "{:#}",
            load_status(tmp.path(), "af_01NORECORD").unwrap_err()
        );
        assert!(msg.contains("agentiflow.json"), "{msg}");
    }

    // ---- send / stop ---------------------------------------------------------

    fn drained(global: &Path, id: &str) -> Vec<rupu_agentiflow::Control> {
        OperatorQueue::new(agentiflow_dir(global).join(id))
            .drain()
            .unwrap()
    }

    fn caps() -> rupu_fleet::BusCaps {
        rupu_fleet::BusCaps::default()
    }

    /// The flow's lead, joined to its space as a running flow's is.
    fn join_lead(global: &Path, id: &str) -> rupu_fleet::Bus {
        let bus =
            rupu_fleet::Bus::open(&agentiflow_dir(global).join(id), rupu_fleet::address::LEAD);
        bus.join(rupu_fleet::Member {
            codename: None,
            agent: "lead".into(),
            run_id: id.into(),
            step_id: None,
            unit: None,
            kind: "flow_lead".into(),
            parent_run_id: None,
            pid: None,
            work_execution_id: None,
        })
        .unwrap();
        bus
    }

    fn logged(bus: &rupu_fleet::Bus) -> Vec<rupu_fleet::LogMessage> {
        bus.read_log(None, usize::MAX)
            .unwrap()
            .lines
            .into_iter()
            .filter_map(|l| match l {
                rupu_fleet::LogLine::Msg(m) => Some(m),
                rupu_fleet::LogLine::Seen { .. } => None,
            })
            .collect()
    }

    #[test]
    fn send_reaches_the_lead_through_the_message_space() {
        let tmp = seeded_global();
        let g = tmp.path();
        let lead = join_lead(g, "af_01NEWER");
        // The compact fragment `list` prints resolves, as it does for `status`.
        let first = send(g, "01NEWER", "focus on auth", false, caps()).unwrap();
        let second = send(g, "af_01NEWER", "drop that, now", true, caps()).unwrap();

        let msgs = logged(&lead);
        assert_eq!(msgs.len(), 2);
        assert_eq!(first, format!("sent {} to lead of af_01NEWER", msgs[0].id));
        assert_eq!(second, format!("sent {} to lead of af_01NEWER", msgs[1].id));
        for m in &msgs {
            assert_eq!(m.kind, rupu_fleet::MessageKind::Operator);
            assert_eq!(m.from, "operator");
            assert_eq!(m.via, Some(rupu_fleet::OperatorVia::Cli));
            assert_eq!(m.delivery.resolved, ["lead"]);
        }
        assert_eq!(msgs[0].body, "focus on auth");
        assert!(!msgs[0].urgent);
        assert_eq!(msgs[1].body, "drop that, now");
        assert!(msgs[1].urgent, "--now marks it urgent");
        // In the lead's inbox, for its next model call; nothing queued.
        assert_eq!(lead.mailbox.drain("lead").unwrap().len(), 2);
        assert!(drained(g, "af_01NEWER").is_empty());
    }

    #[test]
    fn send_says_who_a_message_did_not_reach() {
        let tmp = seeded_global();
        // The lead hasn't joined the space: logged, delivered to no one.
        let line = send(tmp.path(), "af_01NEWER", "hello", false, caps()).unwrap();
        let (sent, undelivered) = line.split_once('\n').expect("{line}");
        assert!(sent.starts_with("sent msg_"), "{line}");
        assert_eq!(undelivered, "not delivered to lead: no_lead");
    }

    #[test]
    fn send_to_a_run_that_isnt_running_fails_naming_why() {
        let tmp = seeded_global();
        let g = tmp.path();
        let msg = send(g, "af_01OLDER", "hello", false, caps())
            .unwrap_err()
            .to_string();
        assert_eq!(
            msg,
            "agentiflow `af_01OLDER` is not running (completed): it takes no message"
        );
        assert!(!agentiflow_dir(g).join("af_01OLDER/log.jsonl").exists());

        // `running` on disk, but its coordinator is gone.
        let dir = agentiflow_dir(g).join("af_01NEWER");
        let mut rec = AgentiflowRecord::read(&dir).unwrap();
        rec.runner_pid = Some(u32::MAX - 7);
        rec.write(&dir).unwrap();
        let msg = send(g, "af_01NEWER", "hello", true, caps())
            .unwrap_err()
            .to_string();
        assert!(msg.contains("is no longer running"), "{msg}");
        assert!(!dir.join("log.jsonl").exists());
    }

    #[test]
    fn stop_to_a_finished_run_says_so_and_queues_nothing() {
        let tmp = seeded_global();
        let g = tmp.path();
        for now in [false, true] {
            assert_eq!(
                stop(g, "af_01OLDER", now).unwrap(),
                "af_01OLDER already completed"
            );
        }
        assert!(drained(g, "af_01OLDER").is_empty());
        // The finished record is untouched, `--now` included.
        let rec = AgentiflowRecord::read(&agentiflow_dir(g).join("af_01OLDER")).unwrap();
        assert_eq!(rec.status, "completed");
        assert_eq!(rec.stop_reason.as_deref(), Some("goals_met"));
    }

    #[test]
    fn send_and_stop_refuse_an_unknown_or_ambiguous_run() {
        let tmp = seeded_global();
        let g = tmp.path();
        let msg = send(g, "af_01MISSING", "x", false, caps())
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("no agentiflow run matches 'af_01MISSING'"),
            "{msg}"
        );
        let msg = stop(g, "af_01MISSING", true).unwrap_err().to_string();
        assert!(
            msg.contains("no agentiflow run matches 'af_01MISSING'"),
            "{msg}"
        );
        let msg = stop(g, "af_01", false).unwrap_err().to_string();
        assert!(msg.contains("more than one"), "{msg}");
        assert!(drained(g, "af_01NEWER").is_empty());
    }

    #[test]
    fn a_graceful_stop_queues_a_stop_message_and_leaves_the_record_running() {
        let tmp = seeded_global();
        let g = tmp.path();
        assert_eq!(
            stop(g, "01NEWER", false).unwrap(),
            "requested graceful stop of af_01NEWER"
        );
        let controls = drained(g, "af_01NEWER");
        assert!(
            matches!(controls.as_slice(), [rupu_agentiflow::Control::Stop { .. }]),
            "{controls:?}"
        );
        // The envelope, not the CLI, ends a graceful stop.
        let rec = AgentiflowRecord::read(&agentiflow_dir(g).join("af_01NEWER")).unwrap();
        assert_eq!(rec.status, "running");
    }

    /// A `sleep` leading its own process group (as a launched unit does, so its
    /// pid is its pgid), plus a thread that reaps it the moment it dies:
    /// without the waiter a killed child stays a zombie of this process, and
    /// `kill(pid, 0)` reads a zombie as alive.
    #[cfg(unix)]
    fn spawn_sleeper() -> (u32, std::thread::JoinHandle<std::process::ExitStatus>) {
        use std::os::unix::process::CommandExt as _;
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        (
            child.id(),
            std::thread::spawn(move || child.wait().unwrap()),
        )
    }

    #[cfg(unix)]
    fn write_unit(run_dir: &Path, unit: &str, pgid: u32, state: &str) {
        let dir = run_dir.join("units").join(unit);
        std::fs::create_dir_all(&dir).unwrap();
        let status = if state == "done" {
            serde_json::json!({"state": "done", "success": true, "output": "ok"})
        } else {
            serde_json::json!({"state": state})
        };
        std::fs::write(
            dir.join("unit.json"),
            serde_json::json!({"kind": "agent", "pgid": pgid, "status": status}).to_string(),
        )
        .unwrap();
    }

    fn event_lines(run_dir: &Path) -> Vec<serde_json::Value> {
        match std::fs::read_to_string(run_dir.join("events.jsonl")) {
            Ok(raw) => raw
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_stop_signals_the_coordinator_and_the_live_units_and_closes_the_record() {
        use std::os::unix::process::ExitStatusExt as _;
        let tmp = seeded_global();
        let g = tmp.path();
        let run_dir = agentiflow_dir(g).join("af_01NEWER");

        let (coordinator, coordinator_exit) = spawn_sleeper();
        let (live_unit, live_unit_exit) = spawn_sleeper();
        let (finished_unit, finished_unit_exit) = spawn_sleeper();
        write_unit(&run_dir, "unit_live", live_unit, "running");
        // A unit that already finished keeps its process group: not signalled.
        write_unit(&run_dir, "unit_done", finished_unit, "done");
        edit_record(g, "af_01NEWER", |r| r.runner_pid = Some(coordinator));

        assert_eq!(
            stop(g, "af_01NEWER", true).unwrap(),
            "hard-stopped af_01NEWER"
        );

        assert_eq!(
            coordinator_exit.join().unwrap().signal(),
            Some(15),
            "coordinator got SIGTERM"
        );
        assert_eq!(
            live_unit_exit.join().unwrap().signal(),
            Some(15),
            "live unit's group got SIGTERM"
        );
        assert!(
            rupu_agentiflow::pid_is_running(finished_unit),
            "a finished unit is left alone"
        );
        rupu_agentiflow::kill_group(finished_unit);
        finished_unit_exit.join().unwrap();

        let rec = AgentiflowRecord::read(&run_dir).unwrap();
        assert_eq!(rec.status, "failed");
        assert_eq!(rec.stop_reason.as_deref(), Some("operator_stop:now"));
        assert_eq!(rec.runner_pid, None);
        assert!(rec.ended_at.is_some());
        // A hard stop is a signal, not a message.
        assert!(drained(g, "af_01NEWER").is_empty());
        // The coordinator dies on SIGTERM without a word, so the stop writes
        // the terminal event, or the log would end mid-run on a `failed` run.
        let last = event_lines(&run_dir).pop().expect("a terminal event");
        assert_eq!(last["kind"], "run_stopped");
        assert_eq!(last["stop_reason"], "operator_stop:now");
    }

    #[test]
    fn a_hard_stop_with_no_live_coordinator_still_closes_the_record_and_the_log() {
        let tmp = seeded_global();
        let g = tmp.path();
        let run_dir = agentiflow_dir(g).join("af_01NEWER");
        // `runner_pid` is `None` (an older record): nothing to signal.
        assert_eq!(
            stop(g, "af_01NEWER", true).unwrap(),
            "hard-stopped af_01NEWER"
        );
        let rec = AgentiflowRecord::read(&run_dir).unwrap();
        assert_eq!(rec.status, "failed");
        assert_eq!(rec.stop_reason.as_deref(), Some("operator_stop:now"));
        let events = event_lines(&run_dir);
        let last = events.last().expect("a terminal event");
        assert_eq!(last["kind"], "run_stopped");
        assert_eq!(last["stop_reason"], "operator_stop:now");
        assert_eq!(last["detail"], "operator hard stop (--now)");
        assert_eq!(events.len(), 1);
        // The record is final now: a second hard stop leaves it, and the log, be.
        assert_eq!(
            stop(g, "af_01NEWER", true).unwrap(),
            "af_01NEWER already failed"
        );
        assert_eq!(event_lines(&run_dir).len(), 1);
    }

    // ---- generation capability gating ---------------------------------------
    //
    // The mock end-to-end run cannot reach the Anthropic-OAuth branch (the mock
    // seam short-circuits the provider factory), so these are the only coverage
    // of what `generation_capability` offers under each credential.

    async fn classify_generation(
        resolver: rupu_auth::in_memory::InMemoryResolver,
    ) -> Option<GenerationCapability> {
        let cfg = rupu_config::Config::default();
        generation_capability(
            Arc::new(resolver),
            &cfg,
            "anthropic",
            "claude-sonnet-4-6",
            Arc::new(rupu_netflow::NullSink),
        )
        .await
        .expect("classifying generation is never a launch error for these credentials")
    }

    #[tokio::test]
    async fn generation_is_off_under_an_anthropic_oauth_credential() {
        let _g = crate::test_support::ENV_LOCK.lock().await;
        // The mock seam would build a mock for ANY credential and hide the branch.
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        let resolver = rupu_auth::in_memory::InMemoryResolver::new();
        resolver
            .put(
                rupu_auth::ProviderId::Anthropic,
                rupu_providers::AuthMode::Sso,
                rupu_auth::StoredCredential {
                    credentials: rupu_providers::auth::AuthCredentials::OAuth {
                        access: "sk-ant-oat01-access".into(),
                        refresh: "refresh".into(),
                        expires: u64::MAX,
                        extra: Default::default(),
                    },
                    refresh_token: Some("refresh".into()),
                    expires_at: None,
                },
            )
            .await;
        assert!(classify_generation(resolver).await.is_none());
    }

    #[tokio::test]
    async fn generation_is_on_under_an_anthropic_api_key() {
        let _g = crate::test_support::ENV_LOCK.lock().await;
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        let resolver = rupu_auth::in_memory::InMemoryResolver::new();
        resolver
            .put(
                rupu_auth::ProviderId::Anthropic,
                rupu_providers::AuthMode::ApiKey,
                rupu_auth::StoredCredential::api_key("sk-ant-api03-test"),
            )
            .await;
        let generation = classify_generation(resolver)
            .await
            .expect("an API key can be built synchronously");
        assert_eq!(generation.provider, "anthropic");
        // The factory the tool calls builds without a runtime or the network.
        let _provider = (generation.factory)();
    }

    #[tokio::test]
    async fn generation_is_off_when_the_generating_provider_has_no_credential() {
        let _g = crate::test_support::ENV_LOCK.lock().await;
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        assert!(
            classify_generation(rupu_auth::in_memory::InMemoryResolver::new())
                .await
                .is_none()
        );
    }
}

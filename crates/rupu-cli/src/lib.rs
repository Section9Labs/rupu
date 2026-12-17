//! rupu-cli — the `rupu` binary.
//!
//! `pub async fn run(args)` is the testable entry point: it parses
//! the command line via clap, dispatches to a subcommand handler in
//! [`cmd`], and returns an `ExitCode`. The binary's `main.rs` is a
//! one-line wrapper that calls into here.

pub use rupu_runtime::accounts;
pub mod build_info;
pub mod cmd;
pub mod cp_admin_ops;
pub mod cp_agent_launcher;
pub mod cp_agentiflow_launcher;
pub mod cp_definition_generator;
pub mod cp_inventory;
pub mod cp_issues;
pub mod cp_forge_writer;
pub mod cp_launcher;
pub(crate) mod cp_managed_mcp;
pub mod cp_model_catalog;
pub mod cp_repos;
mod cp_review_detail;
mod cp_review_pages;
pub mod cp_scm;
pub mod cp_session_mutator;
pub mod cp_session_commands;
pub mod cp_session_sender;
pub mod cp_session_starter;
pub mod cp_transcript_mutator;
pub mod crash;
pub mod exit;
pub mod findings_opts;
pub mod fleet_unit_dispatcher;
pub mod logging;
pub(crate) mod managed_compaction;
pub mod managed_command_supervisor;
pub(crate) mod managed_producer;
pub mod netflow_sink;
pub mod output;
pub mod paths;
pub mod resume;
#[cfg(unix)]
pub(crate) mod session_approval_channel;
pub use rupu_scm::run_target;
pub mod standalone_run_metadata;
/// The embedded `rupu init` samples and the stock fleet (`rupu-templates`).
pub use rupu_templates as templates;
pub mod update_notice;

#[cfg(test)]
pub(crate) mod test_support {
    use tokio::sync::Mutex;

    pub static ENV_LOCK: Mutex<()> = Mutex::const_new(());

    /// The stack the real `rupu` binary drives the CLI on: `main`'s 8 MiB, where
    /// a test thread gets 2 MiB. A debug build's poll frames along a workflow
    /// run (`run_workflow` → `run_node`, each tens of KiB) outgrow a test
    /// thread's stack on the run / resume paths, so a test that drives one in
    /// process runs its whole body here, on a fresh multi-thread runtime as
    /// `#[tokio::main]` gives the binary. A panic in `body` fails the calling test.
    pub fn on_main_sized_stack<F, Fut>(body: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()>,
    {
        const MAIN_THREAD_STACK: usize = 8 * 1024 * 1024;
        let thread = std::thread::Builder::new()
            .name(std::thread::current().name().unwrap_or("test").to_string())
            .stack_size(MAIN_THREAD_STACK)
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime")
                    .block_on(body())
            })
            .expect("spawn the test body's thread");
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }

    /// Installs the process-level rustls `CryptoProvider` once per test
    /// binary. `main.rs` does this at real-binary startup (the dep tree
    /// enables both the `aws-lc-rs` and `ring` rustls providers, so rustls
    /// 0.23 can't auto-select one), but `cargo test --lib` never runs
    /// `main()`. Any test that builds a real `RepoConnector` (github/gitlab/
    /// jira/linear reqwest clients) needs a provider installed before its
    /// first TLS-capable request or it panics. Idempotent and safe to call
    /// from every test, even ones that don't touch a connector.
    pub fn ensure_crypto_provider() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        });
    }

    /// A shell script standing in for the real `rupu` binary, ready to be
    /// exec'd by the code under test.
    ///
    /// Written at `path` with `body` under a `#!/bin/sh` line that first
    /// honours `RUPU_TEST_SCRIPT_DRYRUN` (set: exit 0 before doing
    /// anything), made executable, and then exec'd once in that dry-run
    /// mode — retried on `ExecutableFileBusy` for up to 5s — before it is
    /// handed over. On Linux an exec fails with ETXTBSY while any process
    /// holds the file open for writing: another test thread that forks
    /// while `std::fs::write`'s descriptor is still open gives its child a
    /// copy that lives until that child's own exec closes it (CLOEXEC),
    /// and a `resume_one_run` / `run_gate_sweep` spawn landing in that
    /// window fails as a plain spawn error — logged, the marker cleared,
    /// nothing captured — which is what the CI failure at
    /// `poll_captured_argv` was. Once one exec has succeeded no writer is
    /// left (the descriptor is closed here, and the forked copies only ever
    /// go away), so the spawn under test cannot hit it.
    pub fn exec_ready_script(path: &std::path::Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            path,
            format!("#!/bin/sh\n[ -n \"$RUPU_TEST_SCRIPT_DRYRUN\" ] && exit 0\n{body}"),
        )
        .unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::process::Command::new(path)
                .env("RUPU_TEST_SCRIPT_DRYRUN", "1")
                .status()
            {
                Ok(status) => {
                    assert!(status.success(), "dry run of {}: {status}", path.display());
                    return path.to_path_buf();
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("dry run of {}: {e}", path.display()),
            }
        }
    }
}

use clap::{CommandFactory, Parser, Subcommand};
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "rupu",
    version = build_info::version_line_static(),
    about = "Agentic code-development CLI",
    long_about = None
)]
pub struct Cli {
    /// Structured output format for commands that support tabular/report views.
    #[arg(long, global = true)]
    pub format: Option<output::formats::OutputFormat>,
    /// Show absolute ISO timestamps in tables instead of relative ages.
    /// Useful when correlating a run against external logs.
    #[arg(long, global = true)]
    pub absolute: bool,
    /// Keep every table column, including ones that are empty for every
    /// row shown. Columns are otherwise suppressed based on the rows
    /// actually displayed, so a filtered listing may show fewer columns.
    #[arg(long, global = true)]
    pub all_columns: bool,
    /// Raise this process's open-file limit (RLIMIT_NOFILE) to N and cap
    /// automatic growth there. Overrides `RUPU_MAX_OPEN_FILES` and
    /// `[runtime].max_open_files`. Wide fan-outs hold several descriptors
    /// per concurrent agent.
    #[arg(long, global = true, value_name = "N")]
    pub max_open_files: Option<u64>,
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// One-shot agent run, or pause/resume a run by id.
    // Not a clap `#[command(subcommand)]`: nesting `pause`/`resume` as
    // named subcommand variants alongside the agent-run launcher broke
    // flag-first invocations (`rupu run --tmp <ref>`). See `cmd::run`'s
    // module doc for the full root-cause writeup. Instead this captures
    // its trailing tokens verbatim and hands them to `cmd::run::classify`
    // for the actual pause/resume-vs-launch dispatch.
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        argv: Vec<String>,
    },
    /// Manage agents.
    Agent {
        #[command(subcommand)]
        action: cmd::agent::Action,
    },
    /// Manage workflows.
    Workflow {
        #[command(subcommand)]
        action: cmd::workflow::Action,
    },
    /// Run goal-directed agent fleets (agentiflows).
    Agentiflow {
        #[command(subcommand)]
        action: cmd::agentiflow::Action,
    },
    /// Talk to a run as its operator: its message space's messages,
    /// participants, and sending into it.
    Message {
        #[command(subcommand)]
        action: cmd::message::Action,
    },
    /// Run autonomous workflows against persistent issue state.
    Autoflow {
        #[command(subcommand)]
        action: cmd::autoflow::Action,
    },
    /// Browse transcripts.
    Transcript {
        #[command(subcommand)]
        action: cmd::transcript::Action,
    },
    /// Get / set configuration values.
    Config {
        #[command(subcommand)]
        action: cmd::config::Action,
    },
    /// Shared revisioned notes for an exact registered project.
    ProjectNotes(cmd::project_notes::Args),
    /// Customers: group projects under a customer with its own config layer.
    Customer {
        #[command(subcommand)]
        action: cmd::customer::Action,
    },
    /// Manage UI themes and palette imports.
    Ui {
        #[command(subcommand)]
        action: cmd::ui::Action,
    },
    /// Prune archived local sessions and transcripts.
    Cleanup(cmd::cleanup::Args),
    /// Manage provider credentials.
    Auth {
        #[command(subcommand)]
        action: cmd::auth::Action,
    },
    /// List or refresh available models.
    Models {
        #[command(subcommand)]
        action: cmd::models::Action,
    },
    /// Manage per-run netflow ledgers (retention / pruning).
    Netflow {
        #[command(subcommand)]
        action: cmd::netflow::Action,
    },
    /// SCM repository operations.
    Repos {
        #[command(subcommand)]
        action: cmd::repos::Action,
    },
    /// Multi-account SCM routing: rules and the account roster.
    Scm {
        #[command(subcommand)]
        action: cmd::scm::Action,
    },
    /// Persistent agent sessions.
    Session {
        #[command(subcommand)]
        action: cmd::session::Action,
    },
    /// Issue-tracker operations (list / show / run a workflow).
    Issues {
        #[command(subcommand)]
        action: cmd::issues::Action,
    },
    /// Bootstrap a new rupu project (`.rupu/agents`, `.rupu/workflows`,
    /// `.rupu/netflow`, config).
    Init(cmd::init::InitArgs),
    /// Deprecated: `mcp serve` runs `rupu cp serve --no-web` (the MCP over
    /// HTTP at `/mcp`).
    Mcp {
        #[command(subcommand)]
        action: cmd::mcp::Action,
    },
    /// Inspect agentic coverage ledgers and concern catalogs.
    Coverage {
        #[command(subcommand)]
        action: cmd::coverage::Action,
    },
    /// Install the stock security-assessment fleet (the generic agents +
    /// workflows the built-in engagement profiles name) into `~/.rupu`.
    Fleet {
        #[command(subcommand)]
        action: cmd::fleet::Action,
    },
    /// Agent Skills: install, update, list, show and validate SKILL.md skills.
    Skill {
        #[command(subcommand)]
        action: cmd::skill::Action,
    },
    /// Finding reports: the embedded report schema, and report exports.
    Findings {
        #[command(subcommand)]
        action: cmd::findings::Action,
    },
    /// Schedule-driven workflow firing (designed for system cron).
    Cron {
        #[command(subcommand)]
        action: cmd::cron::Action,
    },
    /// Webhook receiver for event-triggered workflows (GitHub / GitLab).
    Webhook {
        #[command(subcommand)]
        action: cmd::webhook::Action,
    },
    /// Control-plane HTTP server for the rupu web UI.
    Cp {
        #[command(subcommand)]
        action: cmd::cp::Action,
    },
    /// Aggregate token spend across persisted transcripts.
    ///
    /// Costs are list-price estimates from `[pricing]` and the built-in
    /// table, priced per call (long-context tiers, cache reads and writes);
    /// `*` marks a cost that is partial or inexact.
    Usage(Box<cmd::usage::UsageArgs>),
    /// Re-attach to an existing run.
    Watch(cmd::watch::WatchArgs),
    /// Generate or install shell-completion scripts.
    Completions {
        #[command(subcommand)]
        action: cmd::completions::Action,
    },
    /// Manage named rupu-cp hosts (add / list / remove).
    Host {
        #[command(subcommand)]
        action: cmd::host::Action,
    },
    /// Dial-home tunnel agent + node enrollment.
    Node(cmd::node::NodeArgs),
    /// Download and install the latest release for the configured channel.
    Update(cmd::update::UpdateArgs),
    /// Render the man page to stdout.
    #[command(hide = true)]
    Man,
    /// Internal: privileged install step invoked by `rupu update` via
    /// `sudo` when the install directory isn't user-writable.
    #[command(name = "__apply-update", hide = true)]
    ApplyUpdate(cmd::apply_update::ApplyUpdateArgs),
    /// Internal: remote workspace stage/collect helper (SSH workspace sync).
    #[command(name = "__workspace", hide = true)]
    Workspace {
        #[command(subcommand)]
        action: cmd::workspace_helper::WorkspaceHelperAction,
    },
    /// Internal: cache skills shipped to this host (placed-unit skills).
    #[command(name = "__skills", hide = true)]
    Skills {
        #[command(subcommand)]
        action: cmd::skills_helper::SkillsHelperAction,
    },
    /// Internal: print this build's host features (SSH capability probe).
    #[command(name = "__features", hide = true)]
    Features,
    /// Internal: read or write a run's message space as its operator (SSH
    /// transport); the protocol is `cmd::message::HelperAction`'s.
    #[command(name = "__message", hide = true)]
    MessageHelper {
        #[command(subcommand)]
        action: cmd::message::HelperAction,
    },
    /// Internal: print a run's board as one JSON object (SSH transport);
    /// the protocol is `cmd::board_helper`'s.
    #[command(name = "__board", hide = true)]
    BoardHelper { id: String },
    /// Internal: stream a finding artifact from this host's store (SSH artifact pull).
    #[command(name = "__findings", hide = true)]
    FindingsHelper {
        #[command(subcommand)]
        action: cmd::findings_helper::FindingsHelperAction,
    },
}

/// Commands that take over the terminal with a live, in-place view
/// (alternate screen or a live stdout feed). Their `tracing` output MUST go
/// to the log file via [`logging::init_to_file`], never stderr — otherwise a
/// log line (e.g. the provider's `WARN transient provider error, retry …`)
/// punches through, and because it ends in a newline it scrolls the
/// alternate screen out from under the diff renderer, corrupting the fixed
/// header / footer regions.
///
/// Every command that opens such a view belongs here. In particular both
/// `workflow run` AND `workflow resume` reach `run_workflow_with_live_view`
/// (the dashboard), so BOTH must be listed — a `resume` left on stderr was
/// the "bars hopping" corruption. `workflow approve` / `reject` only drive
/// the headless `crate::resume` primitives (line printers), so they stay on
/// stderr. The exhaustive unit test below pins this set. `run list` and
/// `run show` are headless queries (JSON / tables on stdout, warnings on
/// stderr — e.g. a customer assignment `run list` could not read), so they
/// stay on stderr too.
fn owns_live_terminal(cmd: &Cmd) -> bool {
    if let Cmd::Run { argv } = cmd {
        return !matches!(argv.first().map(String::as_str), Some("list" | "show"));
    }
    matches!(
        cmd,
        Cmd::Watch(_)
            | Cmd::Session {
                action: cmd::session::Action::Start(_)
                    | cmd::session::Action::Send(_)
                    | cmd::session::Action::Attach { .. }
                    | cmd::session::Action::RunTurn(_)
            }
            | Cmd::Workflow {
                action: cmd::workflow::Action::Run { .. }
                    | cmd::workflow::Action::Resume { .. }
            }
            | Cmd::Autoflow {
                action: cmd::autoflow::Action::Run { .. }
            }
    )
}

/// Testable entrypoint. Parses `args` (typically from `std::env::args`),
/// dispatches, and returns an `ExitCode`. Tests pass synthetic argv.
pub async fn run(args: Vec<String>) -> ExitCode {
    // Dynamic shell-completion entrypoint. When the `COMPLETE` env var
    // is set (the protocol used by the bootstrap script that
    // `rupu completions` installs), `complete()` prints the candidate
    // list or registration script and exits before any normal CLI
    // processing. No-op when the env var is unset.
    clap_complete::CompleteEnv::with_factory(Cli::command).complete();

    crash::install_panic_hook();

    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            // clap handles --help / --version with its own non-zero codes;
            // surface them faithfully.
            e.exit();
        }
    };

    if let Some(format) = cli
        .format
        .filter(|format| *format != output::formats::OutputFormat::Table)
    {
        if let Err(error) = ensure_output_format_supported(&cli.command, format) {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
    }

    // SIGTERM — what a workflow-run cancel sends the run's `runner_pid` —
    // would otherwise kill the process mid-way through persisting an OAuth
    // token refresh. The handler (its own thread) drains those, bounded,
    // then lets the signal kill the process. `autoflow serve` and
    // `agentiflow serve` shut down gracefully on SIGTERM themselves (and
    // `main` drains after they return); under this handler a SIGTERM would
    // kill them mid-sweep instead.
    if !matches!(
        cli.command,
        Cmd::Autoflow {
            action: cmd::autoflow::Action::Serve { .. }
        } | Cmd::Agentiflow {
            action: cmd::agentiflow::Action::Serve
        }
    ) {
        exit::install_sigterm_handler();
    }
    if matches!(
        cli.command,
        Cmd::Run { .. }
            | Cmd::Workflow {
                action: cmd::workflow::Action::Run { .. } | cmd::workflow::Action::Resume { .. }
            }
    ) {
        exit::install_sigint_child_stop();
    }
    exit::hold_test_credential_write();

    // Run / Workflow Run+Resume / Watch / Session live views own a live
    // stdout surface. Tracing on stderr would bleed through and corrupt it,
    // so route logs to the rupu log file for those commands; everything else
    // keeps stderr. [`owns_live_terminal`] is the single, tested home for
    // this set.
    let is_output_cmd = owns_live_terminal(&cli.command);
    // Load config BEFORE logging init so `log_level` can act as the
    // `RUPU_LOG` fallback (ISSUES.md I-14). This is the same cheap layered
    // read the update-notice block below does; it is reused there.
    let cli_cfg = cmd::update::load_cli_config();
    let cfg_log_level = cli_cfg.log_level.as_deref();
    if is_output_cmd {
        logging::init_to_file(cfg_log_level);
    } else {
        logging::init(cfg_log_level);
    }

    // Raise the open-file limit before any work (macOS gives GUI/launchd
    // spawned processes a soft limit of 256, which a fan-out of concurrent
    // agents exhausts). Children — detached runs, sub-agents — inherit it.
    // Fan-out admission (`rupu_agent::fd_budget`) grows it further on
    // demand, up to this value when set.
    let env_max_open_files = std::env::var("RUPU_MAX_OPEN_FILES")
        .ok()
        .and_then(|v| match v.trim().parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => {
                tracing::warn!(value = %v, "ignoring RUPU_MAX_OPEN_FILES: not a positive integer");
                None
            }
        });
    let fd_report = rupu_agent::fd_budget::configure(
        cli.max_open_files
            .or(env_max_open_files)
            .or(cli_cfg.runtime.max_open_files),
    );
    tracing::debug!(?fd_report, "open-file limit configured");

    // Machine-level job admission: a process-wide ceiling on concurrent local
    // agent jobs plus a memory watchdog, so a wide fan-out / `split:` DAG
    // cannot drive the host out of memory regardless of what a workflow
    // declares. Same `[runtime]` config as the fd limit; env overrides
    // (`RUPU_MAX_CONCURRENT_JOBS` / `RUPU_MIN_FREE_MEMORY_MB`) are applied
    // inside `configure`. Inert for single-agent runs (one permit, taken at
    // once); it bounds the orchestrator fan-out.
    rupu_runtime::admission::configure(&cli_cfg.runtime);
    {
        let gate = rupu_runtime::admission::global();
        tracing::debug!(
            ceiling = ?gate.ceiling(),
            min_free_mb = gate.min_free_bytes() / (1024 * 1024),
            "job admission configured"
        );
    }

    // Passive "update available" notice: interactive, non-structured
    // invocations only, and never for `rupu update`/`rupu
    // __apply-update` themselves (those already report update status
    // directly).
    let is_update_cmd = matches!(cli.command, Cmd::Update(_) | Cmd::ApplyUpdate(_));
    if !is_update_cmd {
        let structured = cli
            .format
            .map(|format| format != output::formats::OutputFormat::Table)
            .unwrap_or(false);
        let is_tty = update_notice::stderr_is_tty();
        let cfg = &cli_cfg;
        let channel = cfg
            .update
            .channel
            .clone()
            .unwrap_or_else(|| "stable".to_string());
        update_notice::maybe_print(
            cfg.update.check,
            &channel,
            build_info::RELEASE_VERSION,
            is_tty,
            structured,
        );
    }

    match cli.command {
        Cmd::Run { argv } => cmd::run::handle(argv, cli.format).await,
        Cmd::Agent { action } => {
            cmd::agent::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Workflow { action } => {
            cmd::workflow::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Agentiflow { action } => {
            cmd::agentiflow::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Message { action } => {
            cmd::message::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Autoflow { action } => {
            cmd::autoflow::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Transcript { action } => {
            cmd::transcript::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Config { action } => cmd::config::handle(action).await,
        Cmd::ProjectNotes(args) => cmd::project_notes::handle(args, cli.format).await,
        Cmd::Customer { action } => cmd::customer::handle(action, cli.format).await,
        Cmd::Ui { action } => cmd::ui::handle(action, cli.format).await,
        Cmd::Cleanup(args) => cmd::cleanup::handle(args, cli.format).await,
        Cmd::Auth { action } => cmd::auth::handle(action, cli.format).await,
        Cmd::Models { action } => cmd::models::handle(action, cli.format).await,
        Cmd::Netflow { action } => {
            cmd::netflow::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Repos { action } => cmd::repos::handle(action, cli.format).await,
        Cmd::Scm { action } => cmd::scm::handle(action, cli.format).await,
        Cmd::Session { action } => {
            cmd::session::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Issues { action } => cmd::issues::handle(action, cli.format).await,
        Cmd::Init(args) => cmd::init::handle(args).await,
        Cmd::Mcp { action } => cmd::mcp::handle(action).await,
        Cmd::Coverage { action } => cmd::coverage::handle(action, cli.format).await,
        Cmd::Fleet { action } => cmd::fleet::handle(action).await,
        Cmd::Skill { action } => cmd::skill::handle(action, cli.format).await,
        Cmd::Findings { action } => cmd::findings::handle(action, cli.format).await,
        Cmd::Cron { action } => {
            cmd::cron::handle(action, cli.format, cli.absolute, cli.all_columns).await
        }
        Cmd::Webhook { action } => cmd::webhook::handle(action).await,
        Cmd::Cp { action } => cmd::cp::handle(action).await,
        Cmd::Usage(args) => cmd::usage::handle(*args, cli.format).await,
        Cmd::Watch(args) => cmd::watch::handle(args).await,
        Cmd::Completions { action } => cmd::completions::handle(action).await,
        Cmd::Host { action } => cmd::host::handle(action).await,
        Cmd::Node(args) => cmd::node::handle(args).await,
        Cmd::Update(args) => cmd::update::handle(args).await,
        Cmd::Man => cmd::man::handle(),
        Cmd::ApplyUpdate(args) => cmd::apply_update::handle(args),
        Cmd::Workspace { action } => cmd::workspace_helper::handle(action).await,
        Cmd::Skills { action } => cmd::skills_helper::handle(action).await,
        Cmd::Features => cmd::features_helper::handle(),
        Cmd::FindingsHelper { action } => cmd::findings_helper::handle(action).await,
        Cmd::MessageHelper { action } => cmd::message::handle_helper(action),
        Cmd::BoardHelper { id } => cmd::board_helper::handle(&id),
    }
}

fn ensure_output_format_supported(
    command: &Cmd,
    format: output::formats::OutputFormat,
) -> anyhow::Result<()> {
    match command {
        Cmd::Run { argv } => {
            // `rupu run list` / `rupu run show` emit JSON (they are rupu-cp's
            // SSH run-listing / run-detail contracts); every other `rupu run`
            // form is Table-only.
            let allowed: &[output::formats::OutputFormat] = if matches!(
                argv.first().map(String::as_str),
                Some("list") | Some("show")
            ) {
                &[
                    output::formats::OutputFormat::Table,
                    output::formats::OutputFormat::Json,
                ]
            } else {
                &[output::formats::OutputFormat::Table]
            };
            output::formats::ensure_supported("run", format, allowed)
        }
        Cmd::Agent { action } => cmd::agent::ensure_output_format(action, format),
        Cmd::Workflow { action } => cmd::workflow::ensure_output_format(action, format),
        Cmd::Agentiflow { action } => cmd::agentiflow::ensure_output_format(action, format),
        Cmd::Message { action } => cmd::message::ensure_output_format(action, format),
        Cmd::Autoflow { action } => cmd::autoflow::ensure_output_format(action, format),
        Cmd::Transcript { action } => cmd::transcript::ensure_output_format(action, format),
        Cmd::Config { .. } => output::formats::ensure_supported(
            "config",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::ProjectNotes(_) => cmd::project_notes::ensure_output_format(format),
        Cmd::Customer { action } => cmd::customer::ensure_output_format(action, format),
        Cmd::Ui { action } => cmd::ui::ensure_output_format(action, format),
        Cmd::Cleanup(_) => cmd::cleanup::ensure_output_format(format),
        Cmd::Auth { action } => cmd::auth::ensure_output_format(action, format),
        Cmd::Models { action } => cmd::models::ensure_output_format(action, format),
        Cmd::Netflow { action } => cmd::netflow::ensure_output_format(action, format),
        Cmd::Repos { action } => cmd::repos::ensure_output_format(action, format),
        Cmd::Scm { action } => cmd::scm::ensure_output_format(action, format),
        Cmd::Session { action } => cmd::session::ensure_output_format(action, format),
        Cmd::Issues { action } => cmd::issues::ensure_output_format(action, format),
        Cmd::Init(_) => output::formats::ensure_supported(
            "init",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Mcp { .. } => output::formats::ensure_supported(
            "mcp",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Coverage { action } => cmd::coverage::ensure_output_format(action, format),
        Cmd::Fleet { .. } => output::formats::ensure_supported(
            "fleet",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Skill { action } => cmd::skill::ensure_output_format(action, format),
        Cmd::Findings { action } => cmd::findings::ensure_output_format(action, format),
        Cmd::Cron { action } => cmd::cron::ensure_output_format(action, format),
        Cmd::Webhook { .. } => output::formats::ensure_supported(
            "webhook",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Cp { .. } => {
            output::formats::ensure_supported("cp", format, &[output::formats::OutputFormat::Table])
        }
        Cmd::Usage(args) => cmd::usage::ensure_output_format(args, format),
        Cmd::Watch(_) => output::formats::ensure_supported(
            "watch",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Completions { .. } => output::formats::ensure_supported(
            "completions",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Host { .. } => output::formats::ensure_supported(
            "host",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Node(_) => output::formats::ensure_supported(
            "node",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Update(_) => output::formats::ensure_supported(
            "update",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Man => output::formats::ensure_supported(
            "man",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::ApplyUpdate(_) => output::formats::ensure_supported(
            "__apply-update",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Workspace { .. } => output::formats::ensure_supported(
            "__workspace",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Skills { .. } => output::formats::ensure_supported(
            "__skills",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::Features => output::formats::ensure_supported(
            "__features",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::FindingsHelper { .. } => output::formats::ensure_supported(
            "__findings",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::MessageHelper { .. } => output::formats::ensure_supported(
            "__message",
            format,
            &[output::formats::OutputFormat::Table],
        ),
        Cmd::BoardHelper { .. } => output::formats::ensure_supported(
            "__board",
            format,
            &[output::formats::OutputFormat::Table],
        ),
    }
}

/// Arg-parse tests (Task 7, fixed): `rupu run pause|resume <id>` and
/// `rupu workflow pause|resume <id>` parse to the expected typed
/// variants. These are pure clap-derive + `cmd::run::classify` checks —
/// no I/O, no run-store — so they stay fast and independent of the
/// heavier end-to-end tests in `tests/serial/cli_run.rs` / `tests/serial/cli_workflow.rs`.
///
/// The `run_*` tests here cover the T7 regression directly: `Cmd::Run`
/// captures raw argv (not a clap subcommand — see `cmd::run`'s module
/// doc), so both the pause/resume routing AND flag-first launcher
/// parsing are exercised as two stages (`Cli::try_parse_from` captures
/// raw tokens, then `cmd::run::classify` + `parse_launch_args` do the
/// real interpretation).
#[cfg(test)]
mod arg_parse_tests {
    use super::*;

    /// Parse `rupu run <argv...>` down to the raw `Cmd::Run { argv }`
    /// tokens, mirroring exactly what `cmd::run::handle` receives.
    fn parse_run_argv(tail: &[&str]) -> Vec<String> {
        let mut full = vec!["rupu", "run"];
        full.extend_from_slice(tail);
        let cli = Cli::try_parse_from(full).unwrap();
        match cli.command {
            Cmd::Run { argv } => argv,
            other => panic!("expected Cmd::Run, got {other:?}"),
        }
    }

    /// `workflow resume` opens the SAME live dashboard as `workflow run`
    /// (both reach `run_workflow_with_live_view`), so both MUST route tracing
    /// to the log file. A `resume` left on stderr let the provider's retry
    /// WARN punch through and scroll the alternate screen, corrupting the
    /// header/footer ("the bars hopping" bug). `approve` / `reject` are
    /// headless line printers and stay on stderr.
    #[test]
    fn owns_live_terminal_covers_both_dashboard_opening_workflow_actions() {
        let owns = |argv: &[&str]| {
            let cli = Cli::try_parse_from(argv).expect("parse");
            owns_live_terminal(&cli.command)
        };
        // Both dashboard-opening workflow actions route to the log file.
        assert!(owns(&["rupu", "workflow", "run", "mywf"]), "workflow run");
        assert!(
            owns(&["rupu", "workflow", "resume", "run_01ABC"]),
            "workflow resume"
        );
        // The in-place `run` view keeps file logging too.
        assert!(owns(&["rupu", "run", "echo", "hi"]), "run");
        // Headless line-printer / query commands stay on stderr.
        assert!(
            !owns(&["rupu", "workflow", "approve", "run_01ABC"]),
            "workflow approve is headless"
        );
        assert!(
            !owns(&["rupu", "workflow", "reject", "run_01ABC"]),
            "workflow reject is headless"
        );
        assert!(!owns(&["rupu", "workflow", "list"]), "workflow list");
        assert!(
            !owns(&["rupu", "run", "list"]),
            "run list is a headless query"
        );
        assert!(!owns(&["rupu", "run", "show", "run_01ABC"]), "run show");
    }

    #[test]
    fn run_pause_parses_run_id() {
        let argv = parse_run_argv(&["pause", "run_01ABC"]);
        match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Pause { run_id } => assert_eq!(run_id, "run_01ABC"),
            other => panic!("expected RunAction::Pause, got {other:?}"),
        }
    }

    #[test]
    fn run_resume_parses_run_id_and_flags() {
        let argv = parse_run_argv(&["resume", "run_01ABC", "--mode", "bypass", "--plain"]);
        match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Resume {
                run_id,
                mode,
                plain,
                restart_interrupted,
            } => {
                assert_eq!(run_id, "run_01ABC");
                assert_eq!(mode.as_deref(), Some("bypass"));
                assert!(plain);
                assert!(!restart_interrupted, "continuing is the default");
            }
            other => panic!("expected RunAction::Resume, got {other:?}"),
        }
    }

    #[test]
    fn run_resume_parses_restart_interrupted() {
        let argv = parse_run_argv(&["resume", "run_01ABC", "--restart-interrupted"]);
        match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Resume {
                restart_interrupted,
                ..
            } => assert!(restart_interrupted),
            other => panic!("expected RunAction::Resume, got {other:?}"),
        }
    }

    #[test]
    fn run_launch_still_captures_agent_invocation() {
        // Back-compat: `rupu run <agent> ...` (agent name != "pause"/"resume")
        // must still fall through to the launcher, unchanged from before
        // Task 7 introduced the `pause`/`resume` control actions.
        let argv = parse_run_argv(&["echo", "--mode", "bypass", "say hi"]);
        match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Launch(argv) => {
                assert_eq!(argv, vec!["echo", "--mode", "bypass", "say hi"]);
            }
            other => panic!("expected RunAction::Launch, got {other:?}"),
        }
    }

    /// THE T7 regression this task fixes: flag-first launcher
    /// invocations must parse (not hard-fail with "unexpected
    /// argument"), exactly as they did before Task 7 restructured
    /// `Cmd::Run` into a clap subcommand enum. `--tmp`/`--mode`/`--view`/
    /// `--no-stream` all need to land in the fully-parsed `Args`, with
    /// `agent` populated from wherever it falls in argv.
    #[test]
    fn run_flag_first_tmp_parses_into_launcher_args() {
        let argv = parse_run_argv(&["--tmp", "github:owner/repo"]);
        let args = match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Launch(argv) => cmd::run::parse_launch_args(argv)
                .unwrap_or_else(|e| panic!("flag-first `--tmp` should parse, got: {e}")),
            other => panic!("expected RunAction::Launch, got {other:?}"),
        };
        assert!(args.tmp);
        assert_eq!(args.agent, "github:owner/repo");
    }

    #[test]
    fn run_flag_first_mode_parses_into_launcher_args() {
        let argv = parse_run_argv(&["--mode", "bypass", "echo"]);
        let args = match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Launch(argv) => cmd::run::parse_launch_args(argv)
                .unwrap_or_else(|e| panic!("flag-first `--mode` should parse, got: {e}")),
            other => panic!("expected RunAction::Launch, got {other:?}"),
        };
        assert_eq!(args.mode.as_deref(), Some("bypass"));
        assert_eq!(args.agent, "echo");
    }

    #[test]
    fn run_flag_first_view_parses_into_launcher_args() {
        let argv = parse_run_argv(&["--view", "full", "echo"]);
        let args = match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Launch(argv) => cmd::run::parse_launch_args(argv)
                .unwrap_or_else(|e| panic!("flag-first `--view` should parse, got: {e}")),
            other => panic!("expected RunAction::Launch, got {other:?}"),
        };
        assert_eq!(args.view, Some(cmd::ui::LiveViewMode::Full));
        assert_eq!(args.agent, "echo");
    }

    #[test]
    fn run_flag_first_no_stream_parses_into_launcher_args() {
        let argv = parse_run_argv(&["--no-stream", "echo", "hi there"]);
        let args = match cmd::run::classify(argv).unwrap() {
            cmd::run::RunAction::Launch(argv) => cmd::run::parse_launch_args(argv)
                .unwrap_or_else(|e| panic!("flag-first `--no-stream` should parse, got: {e}")),
            other => panic!("expected RunAction::Launch, got {other:?}"),
        };
        assert!(args.no_stream);
        assert_eq!(args.agent, "echo");
        assert_eq!(args.target.as_deref(), Some("hi there"));
    }

    #[test]
    fn workflow_pause_parses_run_id() {
        let cli = Cli::try_parse_from(["rupu", "workflow", "pause", "run_01ABC"]).unwrap();
        match cli.command {
            Cmd::Workflow {
                action: cmd::workflow::Action::Pause { run_id },
            } => assert_eq!(run_id, "run_01ABC"),
            other => panic!("expected Workflow(Pause), got {other:?}"),
        }
    }

    #[test]
    fn workflow_resume_parses_run_id_and_flags() {
        let cli = Cli::try_parse_from([
            "rupu",
            "workflow",
            "resume",
            "run_01ABC",
            "--mode",
            "ask",
            "--plain",
        ])
        .unwrap();
        match cli.command {
            Cmd::Workflow {
                action:
                    cmd::workflow::Action::Resume {
                        run_id,
                        mode,
                        plain,
                        if_unfinished,
                        restart_interrupted,
                    },
            } => {
                assert_eq!(run_id, "run_01ABC");
                assert_eq!(mode.as_deref(), Some("ask"));
                assert!(plain);
                assert!(
                    !if_unfinished,
                    "an operator's resume may retry a finished run"
                );
                assert!(!restart_interrupted, "continuing is the default");
            }
            other => panic!("expected Workflow(Resume), got {other:?}"),
        }
        // How `cp serve` spawns it to serve a request.
        let cli =
            Cli::try_parse_from(["rupu", "workflow", "resume", "run_01ABC", "--if-unfinished"])
                .unwrap();
        match cli.command {
            Cmd::Workflow {
                action: cmd::workflow::Action::Resume { if_unfinished, .. },
            } => assert!(if_unfinished),
            other => panic!("expected Workflow(Resume), got {other:?}"),
        }
    }

    /// What this build advertises, its clap accepts: an SSH coordinator
    /// sends exactly this argv, detached, to a remote whose `rupu
    /// __features` lists `workflow.resume_if_unfinished` — where a flag
    /// clap rejected would fail the resume without a trace.
    #[test]
    fn the_ssh_resume_argv_for_a_remote_advertising_the_flag_parses() {
        assert!(rupu_cp::node::protocol::FeaturesReport::current()
            .supports(rupu_cp::node::protocol::CAP_WORKFLOW_RESUME_IF_UNFINISHED));
        let argv = rupu_cp::host::ssh::resume_argv("run_01ABC", true);
        let cli =
            Cli::try_parse_from(std::iter::once("rupu".into()).chain(argv.to_args())).unwrap();
        match cli.command {
            Cmd::Workflow {
                action:
                    cmd::workflow::Action::Resume {
                        run_id,
                        if_unfinished,
                        ..
                    },
            } => {
                assert_eq!(run_id, "run_01ABC");
                assert!(if_unfinished);
            }
            other => panic!("expected Workflow(Resume), got {other:?}"),
        }
    }

    /// The `rupu __message` argv an SSH coordinator sends to a remote whose
    /// `rupu __features` lists `run.messages`, this build's clap reads as
    /// sent: a body with quotes, a newline and a leading `-` is one value.
    #[test]
    fn the_ssh_message_argv_parses_as_sent() {
        use cmd::message::HelperAction;
        assert!(rupu_cp::node::protocol::FeaturesReport::current()
            .supports(rupu_cp::node::protocol::CAP_RUN_MESSAGES));
        let parse = |argv: Vec<String>| {
            Cli::try_parse_from(std::iter::once("rupu".to_string()).chain(argv))
                .unwrap()
                .command
        };
        let body = "-it's \"done\"\nsecond line";
        let send = rupu_cp::host::ssh::message_send_argv(
            "run_01ABC",
            &rupu_cp::host::connector::OperatorMessageRequest {
                expected_run_id: None,
                to: Some("step:scan".into()),
                body: body.into(),
                urgent: true,
                viewer: Some("matt".into()),
                client: None,
            },
        );
        match parse(send) {
            Cmd::MessageHelper {
                action:
                    HelperAction::Send {
                        id,
                        body: got,
                        to,
                        expected_run_id,
                        urgent,
                        viewer,
                    },
            } => {
                assert_eq!(id, "run_01ABC");
                assert_eq!(got, body);
                assert_eq!(to.as_deref(), Some("step:scan"));
                assert_eq!(expected_run_id, None);
                assert!(urgent);
                assert_eq!(viewer.as_deref(), Some("matt"));
            }
            other => panic!("expected MessageHelper(Send), got {other:?}"),
        }
        let list = rupu_cp::host::ssh::message_list_argv(
            "af_01ABC",
            &rupu_runtime::services::operator::ViewQuery {
                after: Some("msg_01A".into()),
                limit: 7,
                kinds: Some(vec![rupu_fleet::MessageKind::Operator]),
            },
        );
        match parse(list) {
            Cmd::MessageHelper {
                action:
                    HelperAction::List {
                        id,
                        after,
                        limit,
                        kind,
                    },
            } => {
                assert_eq!(id, "af_01ABC");
                assert_eq!(after.as_deref(), Some("msg_01A"));
                assert_eq!(limit, Some(7));
                assert_eq!(kind.as_deref(), Some("operator"));
            }
            other => panic!("expected MessageHelper(List), got {other:?}"),
        }
    }

    /// The `rupu __board` argv an SSH coordinator sends to a remote whose
    /// `rupu __features` lists `run.board`, this build's clap reads as sent.
    #[test]
    fn the_ssh_board_argv_parses_as_sent() {
        assert!(rupu_cp::node::protocol::FeaturesReport::current()
            .supports(rupu_cp::node::protocol::CAP_RUN_BOARD));
        let argv = rupu_cp::host::ssh::board_argv("run_01ABC");
        let cli = Cli::try_parse_from(std::iter::once("rupu".to_string()).chain(argv)).unwrap();
        match cli.command {
            Cmd::BoardHelper { id } => assert_eq!(id, "run_01ABC"),
            other => panic!("expected BoardHelper, got {other:?}"),
        }
    }

    /// The subcommand an SSH coordinator runs to read this build's features
    /// is this one — renamed on one side only, every remote would look like
    /// it predates the features it has.
    #[test]
    fn features_helper_parses_under_the_name_coordinators_run() {
        let cli =
            Cli::try_parse_from(["rupu", rupu_cp::node::protocol::FEATURES_SUBCOMMAND]).unwrap();
        assert!(matches!(cli.command, Cmd::Features), "{:?}", cli.command);
    }

    #[test]
    fn workflow_resume_parses_restart_interrupted() {
        let cli = Cli::try_parse_from([
            "rupu",
            "workflow",
            "resume",
            "run_01ABC",
            "--restart-interrupted",
        ])
        .unwrap();
        match cli.command {
            Cmd::Workflow {
                action:
                    cmd::workflow::Action::Resume {
                        restart_interrupted,
                        ..
                    },
            } => assert!(restart_interrupted),
            other => panic!("expected Workflow(Resume), got {other:?}"),
        }
    }

    #[test]
    fn global_table_flags_parse() {
        let cli = crate::Cli::try_parse_from(["rupu", "--absolute", "session", "list"])
            .expect("cli parses");
        assert!(cli.absolute);
        let cli = crate::Cli::try_parse_from(["rupu", "--all-columns", "session", "list"])
            .expect("cli parses");
        assert!(cli.all_columns);

        // `global = true` is what lets these flags land AFTER the
        // subcommand too (`session list --absolute`), not just before it.
        // Without asserting this position, dropping `global = true` from
        // the `Cli` field would still pass the two cases above.
        let cli = crate::Cli::try_parse_from(["rupu", "session", "list", "--absolute"])
            .expect("cli parses with flag after subcommand");
        assert!(cli.absolute);
        let cli = crate::Cli::try_parse_from(["rupu", "session", "list", "--all-columns"])
            .expect("cli parses with flag after subcommand");
        assert!(cli.all_columns);
    }

    // Threading proof: the flag must reach the renderer, not just parse —
    // that behavioural proof belongs to Task 3/4/5's tests, where
    // --absolute must visibly change a rendered timestamp. This only
    // proves parsing, which already worked (`global = true` above).
    #[test]
    fn transcript_list_honours_absolute() {
        let cli = crate::Cli::try_parse_from(["rupu", "transcript", "list", "--absolute"])
            .expect("parses");
        assert!(cli.absolute);
    }

    #[test]
    fn cron_list_honours_all_columns() {
        let cli = crate::Cli::try_parse_from(["rupu", "cron", "list", "--all-columns"])
            .expect("parses");
        assert!(cli.all_columns);
    }

    #[test]
    fn agent_list_honours_absolute() {
        let cli = crate::Cli::try_parse_from(["rupu", "agent", "list", "--absolute"])
            .expect("parses");
        assert!(cli.absolute);
    }
}

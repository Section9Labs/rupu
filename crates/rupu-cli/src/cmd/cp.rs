//! `rupu cp` — control-plane HTTP server subcommand.

mod bootstrap;

use crate::paths;
use clap::Subcommand;
use rupu_cp::host::bucket::{poll_bucket_run, ObjectStoreBucket};
use rupu_orchestrator::runs::RunStore;
use rupu_runtime::argv::{RunArgv, WorkflowControl};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// The address `cp serve` binds without `--bind` (also `rupu mcp serve`'s).
const DEFAULT_BIND: &str = "127.0.0.1:7878";

#[derive(Subcommand, Debug)]
pub enum Action {
    /// Start the control-plane HTTP server.
    ///
    /// Also runs three in-process background loops on a timer, not just the
    /// HTTP server: the autoflow reconciler, the cron/event-trigger tick, and
    /// the gate sweep (enforces gate `on_timeout` routing and reaps orphaned
    /// runs with a dead `runner_pid`). Each loop is gated by a `[cp]` config
    /// key and defaults to enabled at a 60s interval: `autoflow_reconcile_enabled`,
    /// `cron_tick_enabled`, `gate_sweep_enabled` (see `rupu-config`'s `CpConfig`).
    ///
    /// Exits non-zero immediately if the bind address is already taken; when
    /// the occupant is another rupu control plane, the error names its PID.
    Serve {
        /// Address to bind. Defaults to 127.0.0.1:7878.
        #[arg(long, default_value = DEFAULT_BIND)]
        bind: SocketAddr,
        /// Optional access token. If set, every `/api/*` call needs it, as
        /// `Authorization: Bearer <token>` or the browser's token cookie.
        /// The printed (and auto-opened) URL carries `?token=<token>`; opening
        /// it signs that browser in (cookie set, token dropped from the URL).
        /// `/healthz` and the page shell stay open; the UI shows no data until
        /// the browser is signed in.
        #[arg(long)]
        token: Option<String>,
        /// Read the access token from a private owner-only file for a managed
        /// desktop launch. Requires --ready-file and --launch-id; never prints
        /// a token-bearing URL. The native client removes its token file.
        #[arg(long, conflicts_with = "token", requires_all = ["ready_file", "launch_id"])]
        token_file: Option<std::path::PathBuf>,
        /// Publish a new private rupu.cp.bootstrap.v1 JSON receipt after bind.
        /// The parent directory must already exist, be owned by this user, and
        /// have mode 0700. An existing receipt is never overwritten.
        #[arg(long, requires_all = ["token_file", "launch_id"])]
        ready_file: Option<std::path::PathBuf>,
        /// Unique UUID supplied by the native app for this exact launch.
        #[arg(long, requires_all = ["token_file", "ready_file"])]
        launch_id: Option<String>,
        /// Do not open the served URL in a browser on startup. By default the
        /// URL is opened when running interactively (a terminal); the URL is
        /// printed unless this is a managed desktop launch.
        #[arg(long)]
        no_open: bool,
        /// Serve no web UI or page shell: `/api/*`, `/healthz` and `/mcp`
        /// only. Implies `--no-open`.
        #[arg(long)]
        no_web: bool,
        /// Do not serve the MCP endpoint (`/mcp` is a 404).
        #[arg(long)]
        no_mcp: bool,
        /// Opt in to per-call Ask approvals for authenticated local session workers.
        /// Does not change session modes or enable the operator MCP endpoint.
        #[arg(long, default_value_t = false)]
        enable_session_tool_approvals: bool,
        /// Narrow the MCP to these tools (exact names, `ns.*`, `*`;
        /// comma-separated). Default: every tool.
        #[arg(long, value_delimiter = ',')]
        tools: Vec<String>,
    },
}

/// What `rupu mcp serve` runs: the control plane with no web UI, MCP only
/// narrowed by `tools`, on the default bind.
pub async fn serve_mcp_only(tools: Vec<String>) -> ExitCode {
    handle(Action::Serve {
        bind: DEFAULT_BIND.parse().expect("default bind"),
        token: None,
        token_file: None,
        ready_file: None,
        launch_id: None,
        no_open: true,
        no_web: true,
        no_mcp: false,
        enable_session_tool_approvals: false,
        tools,
    })
    .await
}

/// The catalog tools' context: one `mcp_<ULID>` run identity per server
/// process, the run assembler's call-site context over the project a call
/// names. A call naming a project is assembled from THAT project's layered
/// config (global, its customer, the project: `[bash]`, `[findings]`, the
/// SCM accounts and the customer slug), with an SCM registry snapshot of its
/// own. Enrollment changes apply to new calls; a call naming none uses the
/// global layer. Existing calls keep their captured context.
struct CliContextFactory {
    global: std::path::PathBuf,
    run_id: String,
    global_assembler: Arc<rupu_runtime::assembly::RunAssembler>,
    current_scm: Option<Arc<crate::cp_scm::CurrentScm>>,
    /// Per project id.
    projects: BuildCache<crate::cp_scm::CurrentScm>,
}

/// Values kept per key, each built OUTSIDE the lock: a slow build (a
/// project's SCM discovery) never holds up a caller whose value is cached,
/// or the build of another key. Two first callers of one key may both
/// build; the first to finish is kept.
struct BuildCache<V> {
    map: std::sync::Mutex<HashMap<String, (String, Arc<V>)>>,
}

impl<V> BuildCache<V> {
    fn new() -> Self {
        Self {
            map: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (String, Arc<V>)>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn get_or_build<E>(
        &self,
        key: &str,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<Arc<V>, E> {
        self.get_or_build_versioned(key, "", build)
    }

    fn get_or_build_versioned<E>(
        &self,
        key: &str,
        generation: &str,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<Arc<V>, E> {
        if let Some((version, value)) = self.lock().get(key) {
            if version == generation {
                return Ok(Arc::clone(value));
            }
        }
        let built = Arc::new(build()?);
        let mut map = self.lock();
        if let Some((version, value)) = map.get(key) {
            if version == generation {
                return Ok(Arc::clone(value));
            }
        }
        map.insert(key.to_owned(), (generation.to_owned(), Arc::clone(&built)));
        Ok(built)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

impl CliContextFactory {
    fn new(
        global: std::path::PathBuf,
        global_cfg: &rupu_config::Config,
        resolver: Arc<rupu_auth::KeychainResolver>,
        registry: Arc<rupu_scm::Registry>,
    ) -> Self {
        let global_assembler = Arc::new(rupu_runtime::assembly::RunAssembler::new(
            rupu_runtime::assembly::AssemblyContext {
                config: global_cfg.clone(),
                resolver,
                scm: Some(registry),
                findings: crate::findings_opts::base_options(&global, &global_cfg.findings),
                catalog: Some(Arc::new(rupu_orchestrator::FsCatalog::for_project_root(
                    &global, None,
                ))),
                ..rupu_runtime::assembly::AssemblyContext::minimal(global.clone())
            },
        ));
        Self {
            global,
            run_id: format!("mcp_{}", ulid::Ulid::new()),
            global_assembler,
            current_scm: None,
            projects: BuildCache::new(),
        }
    }

    fn with_current_scm(mut self, current: Arc<crate::cp_scm::CurrentScm>) -> Self {
        self.current_scm = Some(current);
        self
    }

    /// The registered project `ws` names: a project id, or (only when
    /// absolute) the path of one. Anything else is an unknown id.
    fn resolve_project(&self, ws: &str) -> Result<rupu_workspace::Workspace, String> {
        let unknown = || format!("no registered project `{ws}`");
        let store = rupu_workspace::WorkspaceStore {
            root: self.global.join("workspaces"),
        };
        let path = std::path::Path::new(ws);
        if !path.is_absolute() {
            return match store.load(ws) {
                Ok(Some(w)) => Ok(w),
                Ok(None) => Err(unknown()),
                Err(e) => Err(format!("reading project `{ws}`: {e}")),
            };
        }
        let canonical = match path.canonicalize() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(unknown()),
            Err(e) => return Err(format!("reading `{ws}`: {e}")),
        };
        match rupu_workspace::store::find_by_path(&store, &canonical) {
            Ok(Some(w)) => Ok(w),
            Ok(None) => Err(unknown()),
            Err(e) => Err(format!("reading projects: {e}")),
        }
    }

    fn assembler_for(
        &self,
        w: &rupu_workspace::Workspace,
    ) -> Result<Arc<rupu_runtime::assembly::RunAssembler>, String> {
        let source = self.projects.get_or_build_versioned(&w.id, &w.path, || {
            Ok::<_, String>(match &self.current_scm {
                Some(source) => source.project_source(std::path::PathBuf::from(&w.path)),
                None => crate::cp_scm::CurrentScm::new(
                    self.global.clone(),
                    rupu_auth::KeychainResolver::for_home(&self.global),
                )
                .with_project(std::path::PathBuf::from(&w.path)),
            })
        })?;
        let snapshot = tokio::runtime::Handle::current()
            .block_on(source.for_tools())
            .map_err(|_| "current project SCM enrollment unavailable".to_string())?;
        let cfg = snapshot.config.clone();
        let findings = crate::findings_opts::base_options(&self.global, &cfg.findings);
        let catalog = Arc::new(rupu_orchestrator::FsCatalog::for_project_root(
            &self.global,
            snapshot.project_root.as_deref(),
        ));
        Ok(Arc::new(rupu_runtime::assembly::RunAssembler::new(
            rupu_runtime::assembly::AssemblyContext {
                catalog: Some(catalog),
                project_root: snapshot.project_root.clone(),
                customer: snapshot.customer.clone(),
                config: cfg,
                resolver: Arc::clone(&snapshot.resolver),
                scm: snapshot.available.then(|| Arc::clone(&snapshot.registry)),
                findings,
                ..rupu_runtime::assembly::AssemblyContext::minimal(self.global.clone())
            },
        )))
    }
}

impl rupu_mcp::ContextFactory for CliContextFactory {
    fn context_task(
        self: Arc<Self>,
        workspace: Option<String>,
    ) -> Box<dyn FnOnce() -> Result<rupu_tools::ToolContext, String> + Send> {
        let captured = rupu_runtime::managed_work::Context::current();
        Box::new(move || {
            let context = captured.map_err(|error| error.to_string())?;
            rupu_runtime::managed_work::scope_sync(context, || self.context(workspace.as_deref()))
        })
    }
    fn catalog_context(&self) -> Result<rupu_tools::ToolContext, String> {
        Ok(self.global_assembler.call_site_context(
            rupu_tools::RunIdentity {
                run_id: self.run_id.clone(),
                surface: rupu_tools::Surface::Agent,
                scope_name: Some("mcp".into()),
                ..Default::default()
            },
            &rupu_runtime::assembly::WorkspaceBinding {
                id: String::new(),
                path: self.global.clone(),
            },
            Arc::new(rupu_netflow::NullSink),
        ))
    }
    fn context(&self, workspace: Option<&str>) -> Result<rupu_tools::ToolContext, String> {
        use rupu_runtime::assembly::WorkspaceBinding;
        // ContextFactory is invoked on the catalog's blocking pool. Refresh
        // enrollment once per call; existing calls/runs keep their assembler.
        let current = self
            .current_scm
            .as_ref()
            .map(|source| {
                tokio::runtime::Handle::current()
                    .block_on(source.for_tools())
                    .map_err(|_| "current SCM enrollment unavailable".to_string())
            })
            .transpose()?;
        let global_assembler = current
            .as_ref()
            .map(|snapshot| {
                Self::new(
                    self.global.clone(),
                    &snapshot.config,
                    Arc::clone(&snapshot.resolver),
                    Arc::clone(&snapshot.registry),
                )
                .global_assembler
            })
            .unwrap_or_else(|| Arc::clone(&self.global_assembler));
        let (assembler, binding) = match workspace {
            None => (
                global_assembler,
                WorkspaceBinding {
                    id: String::new(),
                    path: self.global.clone(),
                },
            ),
            Some(ws) => {
                let w = self.resolve_project(ws)?;
                let assembler = self.assembler_for(&w)?;
                (
                    assembler,
                    WorkspaceBinding {
                        id: w.id,
                        path: std::path::PathBuf::from(w.path),
                    },
                )
            }
        };
        let mut context = assembler.call_site_context(
            rupu_tools::RunIdentity {
                run_id: self.run_id.clone(),
                surface: rupu_tools::Surface::Agent,
                scope_name: Some("mcp".into()),
                ..Default::default()
            },
            &binding,
            // A long-lived server is no run: a served `bash`'s flows have no
            // run ledger to land in.
            Arc::new(rupu_netflow::NullSink),
        );
        if workspace.is_none() && current.as_ref().is_some_and(|snapshot| !snapshot.available) {
            context.services.scm = None;
        }
        Ok(context)
    }
}

pub async fn handle(action: Action) -> ExitCode {
    let result = match action {
        Action::Serve {
            bind,
            token,
            token_file,
            ready_file,
            launch_id,
            no_open,
            no_web,
            no_mcp,
            enable_session_tool_approvals,
            tools,
        } => {
            if no_mcp && !tools.is_empty() {
                eprintln!("error: --tools needs the MCP; drop --no-mcp");
                return ExitCode::FAILURE;
            }
            if no_web && no_mcp {
                eprintln!("error: nothing to serve: --no-web and --no-mcp together");
                return ExitCode::FAILURE;
            }
            let mut managed = match bootstrap::prepare(bind, token_file, ready_file, launch_id) {
                Ok(value) => value,
                Err(error) => {
                    eprintln!("error: managed control-plane startup: {error:#}");
                    return ExitCode::FAILURE;
                }
            };
            let token = token.or_else(|| managed.as_ref().map(|value| value.token().to_owned()));
            let global_dir = match paths::global_dir() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("error: {e:#}");
                    return ExitCode::FAILURE;
                }
            };

            // Install ownership before any MCP context or background producer
            // can run. Ordinary/remote CP instances retain no managed authority.
            if let Some(bootstrap) = &managed {
                let activated = rupu_runtime::managed_work::Context::activate(
                    &global_dir,
                    bootstrap.launch_id(),
                )
                .and_then(|context| rupu_runtime::managed_work::set_process_context(Some(context)));
                if let Err(error) = activated {
                    eprintln!("error: managed execution admission: {error}");
                    return ExitCode::FAILURE;
                }
            }

            // One live source for operator routes, MCP and inventory. A new
            // login/configuration is visible on the next request, without
            // restarting the owned CP or replacing an in-flight run's tools.
            let current_scm = Arc::new(crate::cp_scm::CurrentScm::new(
                global_dir.clone(),
                rupu_auth::KeychainResolver::for_home(&global_dir),
            ));
            let initial_scm = match current_scm.for_tools().await {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    eprintln!("error: current SCM configuration or credentials unavailable");
                    return ExitCode::FAILURE;
                }
            };
            let scm_cfg = initial_scm.config.clone();
            let scm_resolver = Arc::clone(&initial_scm.resolver);
            let scm_registry = Arc::clone(&initial_scm.registry);
            // The MCP's catalog tools: the same SCM registry, findings
            // options and global config the control plane serves with.
            let mcp = if no_mcp {
                None
            } else {
                let factory = Arc::new(
                    CliContextFactory::new(
                        global_dir.clone(),
                        &scm_cfg,
                        Arc::clone(&scm_resolver),
                        Arc::clone(&scm_registry),
                    )
                    .with_current_scm(Arc::clone(&current_scm)),
                );
                let catalog = match tokio::task::spawn_blocking(move || {
                    rupu_mcp::CatalogSource::new(factory)
                })
                .await
                {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        eprintln!("error: building the MCP catalog: {e}");
                        return ExitCode::FAILURE;
                    }
                    Err(_) => {
                        eprintln!("error: building the MCP catalog failed");
                        return ExitCode::FAILURE;
                    }
                };
                let unavailable = catalog.unavailable().to_vec();
                let catalog: Arc<dyn rupu_mcp::ToolSource> =
                    Arc::new(crate::cp_managed_mcp::ManagedCatalog::new(catalog));
                // Only tools no source serves: an operator tool covers a
                // catalog tool the catalog could not build.
                let served = rupu_cp::mcp::served_names(Some(&catalog));
                let unserved: Vec<String> = unavailable
                    .iter()
                    .filter(|u| !served.contains(u.tool.as_str()))
                    .map(|u| u.notice_message())
                    .collect();
                if !unserved.is_empty() {
                    tracing::info!("mcp: not served (service missing): {}", unserved.join("; "));
                }
                // A bad `--tools` fails here, before any loop or the bind.
                if let Err(e) = rupu_cp::mcp::validate_tools(&tools, Some(&catalog)) {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
                Some(rupu_cp::mcp::McpOpts {
                    catalog: Some(catalog),
                    tools,
                })
            };

            // Take the bind address BEFORE any background loop exists.
            // Every loop below is joined on the way out, and a loop that
            // is mid-tick (the fleet-inventory SCM refresh fires at spawn
            // and makes one GitHub call per repo) cannot see the shutdown
            // signal until its tick returns — so binding last meant a
            // taken port produced a process that sat for minutes with no
            // listener, an open connection to GitHub, and no error
            // printed (observed 2026-09-04; an operator's "restart" that
            // never stopped the old daemon looked like it had worked).
            // `rupu_cp::bind` also names the daemon that still owns the
            // port when one answers `/healthz` there.
            let listener = match rupu_cp::bind(bind).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("error: {e:#}");
                    return ExitCode::FAILURE;
                }
            };

            if let Some(bootstrap) = &mut managed {
                if let Err(error) = listener
                    .local_addr()
                    .map_err(anyhow::Error::from)
                    .and_then(|address| bootstrap.publish(address))
                {
                    eprintln!("error: managed control-plane readiness: {error:#}");
                    return ExitCode::FAILURE;
                }
            }

            // `cp serve`'s own traffic (fleet HTTP to remote hosts, the ASN
            // refresh download, the SCM registry built below) is
            // deliberately NOT recorded, per the netflow per-run plan: a
            // daemon has no single run to attribute its own egress to, and
            // installing a daemon-lifetime sink here is exactly the "first
            // run wins" defect this plan removes (the old shared
            // `$RUPU_HOME/netflow/flows.jsonl` ledger this used to install
            // via a process-wide `http::init` no longer exists). Every
            // `HostConnector`/ASN-refresh/registry construction below takes
            // `Arc::new(NullSink)` explicitly instead.

            // `[cp]` runtime settings gate the two background-tick loops
            // below (autoflow reconcile / cron tick). A missing/malformed
            // config file just falls back to `CpConfig::default()` — both
            // loops enabled, 60s cadence — same as an absent `[cp]` section.
            // `[netflow]` rides along in the same load: the gate-sweep tick
            // (below) also drives the automatic ASN-table refresh, so it
            // needs `NetflowConfig` alongside `CpConfig`.
            // `autoflow_resolver_accounts` rides along in the same load so
            // the background autoflow tick below (an LLM-driving path) can
            // build a resolver that knows this daemon's declared accounts,
            // rather than one built from a config-less `KeychainResolver::new()`.
            let (cp_runtime_cfg, netflow_cfg, agentiflow_cfg, autoflow_resolver_accounts) = {
                let global_cfg_path = global_dir.join("config.toml");
                let cfg = rupu_config::layer_files_locked(rupu_config::LayerPaths::global_only(
                    &global_cfg_path,
                ))
                .unwrap_or_default();
                let accounts = crate::accounts::account_specs(&cfg);
                (cfg.cp, cfg.netflow, cfg.agentiflow, accounts)
            };
            // Spawn the background resume worker. It builds the SAME
            // RunStore the CP's AppState does (`<global_dir>/runs`), so it
            // claims/approves/resumes runs the web UI marked for resume.
            let store = Arc::new(RunStore::new(global_dir.join("runs")));
            let worker_id = format!("cp-serve-{}", std::process::id());
            let gate_sweep_worker_id = format!("{worker_id}-gate-sweep");
            // This separate opt-in remains off for normal/tokenless startup.
            // The private broker never receives the CP bearer token value.
            #[cfg(unix)]
            let approval_broker = if enable_session_tool_approvals {
                if token.is_none() {
                    eprintln!("error: session tool approvals require authenticated CP startup");
                    return ExitCode::FAILURE;
                }
                match rupu_runtime::session_approvals::broker::Broker::open(global_dir.clone()) {
                    Ok(broker) => Some(broker),
                    Err(_) => {
                        eprintln!(
                            "error: unable to initialize the private session approval broker"
                        );
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                None
            };
            #[cfg(not(unix))]
            if enable_session_tool_approvals {
                eprintln!("error: private session tool approvals are unavailable on this host");
                return ExitCode::FAILURE;
            }

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            tracing::info!(
                worker_id = %worker_id,
                "resume worker active: finishing web-approved gates"
            );
            let worker_handle = tokio::spawn(run_resume_worker(
                Arc::clone(&store),
                worker_id,
                rupu_workspace::HostStore {
                    root: global_dir.join("hosts"),
                },
                shutdown_rx,
            ));
            let poller_handle = tokio::spawn(run_bucket_poller(
                Arc::clone(&store),
                rupu_workspace::HostStore {
                    root: global_dir.join("hosts"),
                },
                shutdown_tx.subscribe(),
            ));

            // Autoflow reconcile loop (T6, dogfood-autoflows): periodically
            // calls the SAME entrypoint `rupu autoflow tick` uses
            // (`autoflow_runtime::tick_with_resolver`, covering both issue
            // and PR entity autoflows) so `cp serve` fires autoflows
            // without a separate `rupu autoflow serve` process or external
            // scheduler. Gated by `[cp].autoflow_reconcile_enabled`
            // (default: on); cadence from `[cp].autoflow_reconcile_interval_secs`
            // (default: 60s).
            let autoflow_resolver: Arc<dyn rupu_auth::CredentialResolver> = Arc::new(
                rupu_auth::KeychainResolver::new().with_accounts(autoflow_resolver_accounts),
            );
            let autoflow_reconcile_handle = tokio::spawn(run_periodic_tick(
                "autoflow-reconcile",
                cp_runtime_cfg.autoflow_reconcile_enabled,
                Duration::from_secs(cp_runtime_cfg.autoflow_reconcile_interval_secs.max(1)),
                shutdown_tx.subscribe(),
                move || {
                    let resolver = Arc::clone(&autoflow_resolver);
                    async move {
                        if let Err(e) =
                            crate::cmd::autoflow_runtime::tick_with_resolver(resolver).await
                        {
                            tracing::warn!(error = %e, "cp serve: autoflow reconcile tick failed");
                        }
                    }
                },
            ));

            // Cron / event-trigger tick loop (T6, dogfood-autoflows):
            // periodically calls the SAME entrypoint `rupu cron tick` uses
            // (`crate::cmd::cron::tick`, covering both cron-scheduled and
            // polled-event workflow fires) so nightly/event-triggered
            // workflows fire without an external `cron` entry. Gated by
            // `[cp].cron_tick_enabled` (default: on); cadence from
            // `[cp].cron_tick_interval_secs` (default: 60s).
            let cron_tick_handle = tokio::spawn(run_periodic_tick(
                "cron-tick",
                cp_runtime_cfg.cron_tick_enabled,
                Duration::from_secs(cp_runtime_cfg.cron_tick_interval_secs.max(1)),
                shutdown_tx.subscribe(),
                {
                    let global = global_dir.clone();
                    move || {
                        let global = global.clone();
                        async move {
                            // One tick at a time per RUPU_HOME: a tick a
                            // `POST /api/cron/tick`, a crontab `rupu cron
                            // tick` or another `cp serve` holds makes this
                            // turn a skip.
                            let _lock =
                                match rupu_orchestrator::cron_triggers::TickLock::try_acquire(
                                    &global,
                                ) {
                                    Ok(Some(lock)) => lock,
                                    Ok(None) => {
                                        tracing::info!("cp serve: cron tick skipped: a tick is already running");
                                        return;
                                    }
                                    Err(e) => {
                                        tracing::warn!(error = %e, "cp serve: cron tick lock unavailable; tick skipped");
                                        return;
                                    }
                                };
                            if let Err(e) =
                                crate::cmd::cron::tick(false, false, false, &mut |_| {}).await
                            {
                                tracing::warn!(error = %e, "cp serve: cron tick failed");
                            }
                        }
                    }
                },
            ));

            // Adapter for rupu-cp's RunLauncher port: spawns detached
            // `rupu workflow run …` children using this same binary.
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: cannot resolve current executable for run launcher: {e}");
                    let _ = shutdown_tx.send(true);
                    let _ = worker_handle.await;
                    return ExitCode::FAILURE;
                }
            };

            // Gate sweep loop (Plan 4): periodically enforces gate
            // `on_timeout` routing (approve/reject/fail) for overdue
            // AwaitingApproval runs, runs the `on_reject` cleanup chain for
            // web-initiated timeout-rejects, and reaps orphaned local runs
            // whose runner process died — so a timed-out gate or a dead
            // runner never wedges Live Events. The gate-sweep BODY (not the
            // loop itself, see below) is gated by `[cp].gate_sweep_enabled`
            // (default: on); cadence from `[cp].gate_sweep_interval_secs`
            // (default: 60s).
            //
            // The same tick also drives the netflow ASN-table refresh
            // (netflow Plan 2, Task 9): rather than a dedicated timer, it
            // piggybacks on this already-running loop and checks
            // `should_refresh_asn` — cheap (an `fs::metadata` call) on every
            // tick, with the actual download spawned off, never inline,
            // only on the rare tick where the table is missing or older
            // than `[netflow].asn_refresh_interval_days`. The operator must
            // never have to run a command for enrichment to work.
            //
            // The tick also reaps orphaned agentiflow runs (a run whose
            // coordinator died), so a CP-only operator needs no separate
            // `rupu agentiflow serve`.
            //
            // The loop's own `enabled` flag (below) is therefore
            // `sweep_or_reaper_enabled(cp, netflow, agentiflow)`
            // (`gate_sweep_enabled || asn_auto_refresh || reaper_enabled`),
            // NOT `gate_sweep_enabled` alone: collapsing the duties into one
            // boolean would mean an operator who disables gate-timeout
            // enforcement but leaves ASN auto-refresh (or the reaper) on —
            // the default for all three — gets zero ticks for the others.
            // Each duty is still gated independently inside the tick:
            // `gate_sweep_enabled` guards whether `run_gate_sweep` itself
            // runs, `reaper_enabled` whether the agentiflow reap runs, and
            // `should_refresh_asn` remains the sole authority over whether
            // the ASN refresh fires.
            let gate_sweep_store = Arc::clone(&store);
            let gate_sweep_hosts = rupu_workspace::HostStore {
                root: global_dir.join("hosts"),
            };
            let gate_sweep_exe = exe.clone();
            let gate_sweep_global = global_dir.clone();
            let gate_sweep_enabled = cp_runtime_cfg.gate_sweep_enabled;
            let agentiflow_reaper_enabled = agentiflow_cfg.reaper_enabled;
            let gate_sweep_handle = tokio::spawn(run_periodic_tick(
                "gate-sweep",
                sweep_or_reaper_enabled(&cp_runtime_cfg, &netflow_cfg, &agentiflow_cfg),
                Duration::from_secs(cp_runtime_cfg.gate_sweep_interval_secs.max(1)),
                shutdown_tx.subscribe(),
                move || {
                    let store = Arc::clone(&gate_sweep_store);
                    let hosts = rupu_workspace::HostStore {
                        root: gate_sweep_hosts.root.clone(),
                    };
                    let exe = gate_sweep_exe.clone();
                    let global = gate_sweep_global.clone();
                    let reap_global = gate_sweep_global.clone();
                    let worker_id = gate_sweep_worker_id.clone();
                    let netflow_cfg = netflow_cfg.clone();
                    async move {
                        if gate_sweep_enabled {
                            run_gate_sweep(store, hosts, exe, worker_id, global).await;
                        }

                        // Best-effort and off the runtime (the reaper blocks):
                        // a reap is logged here, and nothing in it can fail
                        // the tick.
                        if agentiflow_reaper_enabled {
                            let summary = super::agentiflow::reap_orphans(&reap_global).await;
                            if !summary.reaped.is_empty() {
                                tracing::info!(
                                    scanned = summary.scanned,
                                    reaped = ?summary.reaped,
                                    "reaped orphaned agentiflow runs"
                                );
                            }
                        }

                        // ASN freshness. Best-effort and never blocking: a
                        // failed refresh leaves the existing table
                        // untouched and enrichment degrades to "not
                        // loaded" rather than to wrong answers.
                        //
                        // Single-flight guarded: `should_refresh_asn` only
                        // looks at on-disk mtime, so a download that stalls
                        // forever (no server-side close, dead connection
                        // that never times out at the TCP layer) would
                        // otherwise still look "stale" next tick and spawn
                        // a second, overlapping refresh. `AsnTable::write`
                        // uses a FIXED `<path>.db.tmp` intermediate file,
                        // not a per-call unique name, so two concurrent
                        // refreshes would race writing that same file — a
                        // data race, not just wasted bandwidth.
                        // `try_claim_asn_refresh` makes at most one refresh
                        // in flight at a time; the guard is released on
                        // BOTH the `Ok` and `Err` arms so a failed refresh
                        // can never wedge it shut.
                        //
                        // A bounded total timeout closes the other half of
                        // that same hazard: without ONE, a genuinely stuck
                        // download (not a race, just a slow/dead peer)
                        // holds `ASN_REFRESH_IN_FLIGHT` forever, and the
                        // guard above then silently ends auto-refresh for
                        // the rest of the daemon's life — every future tick
                        // sees the guard held and skips. Generous because
                        // this is a multi-megabyte download, not a normal
                        // API call: minutes, not the usual per-request
                        // seconds-scale timeout.
                        const ASN_REFRESH_TIMEOUT: std::time::Duration =
                            std::time::Duration::from_secs(300);
                        if let Some(db) = rupu_netflow::asn::asn_db_path() {
                            if should_refresh_asn(&netflow_cfg, &db)
                                && try_claim_asn_refresh(&ASN_REFRESH_IN_FLIGHT)
                            {
                                let url = netflow_cfg.asn_source_url.clone();
                                tokio::spawn(async move {
                                    let ctx =
                                        rupu_netflow::FlowCtx::system(rupu_netflow::Origin::System);
                                    // `Arc::new(NullSink)`: `cp serve`'s own
                                    // background ASN refresh is daemon
                                    // traffic, not run-scoped — deliberately
                                    // unrecorded (see the netflow sink note
                                    // at the top of `Action::Serve`).
                                    let client = match rupu_netflow::http::client_with(
                                        ctx,
                                        reqwest::Client::builder().timeout(ASN_REFRESH_TIMEOUT),
                                        Arc::new(rupu_netflow::NullSink),
                                    ) {
                                        Ok(c) => c,
                                        Err(e) => {
                                            tracing::warn!(error = %e, "failed to build netflow ASN-refresh client");
                                            ASN_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
                                            return;
                                        }
                                    };
                                    match rupu_netflow::asn::refresh(&url, &db, &client).await {
                                        Ok(()) => {
                                            tracing::info!(path = ?db, "netflow ASN table refreshed")
                                        }
                                        Err(e) => tracing::warn!(
                                            error = %e,
                                            "netflow ASN refresh failed; keeping existing table"
                                        ),
                                    }
                                    ASN_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
                                });
                            }
                        }
                    }
                },
            ));
            let launcher: Arc<dyn rupu_cp::launcher::RunLauncher> =
                Arc::new(crate::cp_launcher::SubprocessLauncher { exe: exe.clone() });

            // Adapter for rupu-cp's AgentLauncher port: spawns detached
            // `rupu run <agent> …` children using this same binary.
            let agent_launcher: Option<Arc<dyn rupu_cp::agent_launcher::AgentLauncher>> = Some(
                Arc::new(crate::cp_agent_launcher::SubprocessAgentLauncher { exe: exe.clone() }),
            );

            // Adapter for rupu-cp's AgentiflowLauncher port: the detached
            // start `rupu agentiflow run --detach` runs, with this binary.
            let agentiflow_launcher: Option<
                Arc<dyn rupu_cp::agentiflow_launcher::AgentiflowLauncher>,
            > = Some(Arc::new(
                crate::cp_agentiflow_launcher::SubprocessAgentiflowLauncher {
                    exe: exe.clone(),
                    global_dir: global_dir.clone(),
                },
            ));

            // Adapter for rupu-cp's SessionSender port: shells
            // `rupu session send <id> "<prompt>" --detach` using this same
            // binary, reusing the launcher's resolved exe.
            let session_sender: Arc<dyn rupu_cp::session_sender::SessionSender> =
                Arc::new(crate::cp_session_sender::SubprocessSessionSender {
                    exe: exe.clone(),
                    #[cfg(unix)]
                    approval_broker: approval_broker.clone(),
                });

            // Adapter for rupu-cp's SessionMutator port: shells
            // `rupu session archive|restore|delete <id>` using this same binary.
            let session_mutator: Option<Arc<dyn rupu_cp::session_mutator::SessionMutator>> = Some(
                Arc::new(crate::cp_session_mutator::SubprocessSessionMutator { exe: exe.clone() }),
            );

            // Adapter for rupu-cp's TranscriptMutator port: shells
            // `rupu transcript archive|delete <id>` using this same binary.
            let transcript_mutator: Option<
                Arc<dyn rupu_cp::transcript_mutator::TranscriptMutator>,
            > = Some(Arc::new(
                crate::cp_transcript_mutator::SubprocessTranscriptMutator { exe: exe.clone() },
            ));

            // Adapter for rupu-cp's AdminOps port: the cron tick (the CLI's
            // own, single-flighted with the loop above) and an autoflow cycle
            // (`rupu autoflow run`, detached).
            let admin_ops: Arc<dyn rupu_cp::admin_ops::AdminOps> =
                Arc::new(crate::cp_admin_ops::CliAdminOps {
                    exe: exe.clone(),
                    global: global_dir.clone(),
                });

            // Adapter for rupu-cp's SessionStarter port: shells
            // `rupu session start <agent> … --detach` using this same binary.
            let session_starter: Option<Arc<dyn rupu_cp::session_starter::SessionStarter>> = Some(
                Arc::new(crate::cp_session_starter::SubprocessSessionStarter {
                    exe,
                    #[cfg(unix)]
                    approval_broker,
                }),
            );

            // Adapter for rupu-cp's SkillInstaller port: the git fetch behind
            // `/api/skills/install|update` (only this crate enables
            // rupu-skills' `git` feature).
            let skill_installer: Option<Arc<rupu_cp::skill_installer::SkillInstaller>> =
                Some(Arc::new(rupu_skills::git::GitFetcher));

            // Adapter for rupu-cp's DefinitionGenerator port: calls the
            // orchestrator generation core with the real resolver.
            let generator: Option<Arc<dyn rupu_cp::definition_generator::DefinitionGenerator>> =
                Some(Arc::new(
                    crate::cp_definition_generator::RuntimeDefinitionGenerator {
                        global_dir: global_dir.clone(),
                    },
                ));

            // Adapter for rupu-cp's ModelCatalog port: the discovered
            // model-limits catalog + manual refetch behind `/api/models*`.
            let model_catalog: Option<Arc<dyn rupu_cp::model_catalog::ModelCatalog>> =
                Some(Arc::new(crate::cp_model_catalog::RuntimeModelCatalog {
                    global_dir: global_dir.clone(),
                }));

            // Repo lister for the web Run target picker. The same SCM registry
            // and repo lister feed the fleet strip's SCM half below — one
            // credential resolution, not two.
            let repo_lister: Arc<dyn rupu_cp::repos::RepoLister> = current_scm.clone();
            let repos: Option<Arc<dyn rupu_cp::repos::RepoLister>> = Some(Arc::clone(&repo_lister));

            // Fleet inventory for the dashboard's fleet strip. Two halves on
            // very different TTLs — providers are one cheap call each, the SCM
            // half is one issue listing per connected repo — so they refresh on
            // separate tasks against one cache. The dashboard only ever reads
            // that cache, never the network.
            let inventory = Arc::new(crate::cp_inventory::CpFleetInventory::new(
                Arc::clone(&scm_resolver),
                Some(crate::cp_inventory::ScmDeps {
                    global_dir: global_dir.clone(),
                    current: Arc::clone(&current_scm),
                }),
            ));
            // One immediate refresh per half so the strip is populated by the
            // time the operator's first page load lands.
            let inventory_handle = {
                let inv = Arc::clone(&inventory);
                let mut shutdown = shutdown_tx.subscribe();
                tokio::spawn(async move {
                    loop {
                        inv.refresh_providers().await;
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_secs(
                                crate::cp_inventory::PROBE_TTL_SECS,
                            )) => {}
                            _ = shutdown.changed() => break,
                        }
                    }
                })
            };
            let scm_inventory_handle = {
                let inv = Arc::clone(&inventory);
                let mut shutdown = shutdown_tx.subscribe();
                tokio::spawn(async move {
                    loop {
                        inv.refresh_scm().await;
                        tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_secs(
                                crate::cp_inventory::SCM_TTL_SECS,
                            )) => {}
                            _ = shutdown.changed() => break,
                        }
                    }
                })
            };

            let options = rupu_cp::ServeOpts {
                bind,
                token,
                global_dir,
                open_browser: managed.is_none() && !no_open && !no_web,
                launcher: Some(launcher),
                session_sender: Some(session_sender),
                repos,
                model_catalog,
                agent_launcher,
                session_starter,
                generator,
                session_mutator,
                transcript_mutator,
                inventory: Some(inventory),
                web: !no_web,
                mcp,
                agentiflow_launcher,
                skill_installer,
                admin_ops: Some(admin_ops),
            };
            let serve_result = if let Some(bootstrap) = &managed {
                rupu_cp::serve_on_managed(listener, options, bootstrap.launch_id()).await
            } else {
                rupu_cp::serve_on(listener, options).await
            };

            // Signal every background loop to stop and wait for them to drain.
            let _ = shutdown_tx.send(true);
            let _ = worker_handle.await;
            let _ = poller_handle.await;
            let _ = autoflow_reconcile_handle.await;
            let _ = cron_tick_handle.await;
            let _ = gate_sweep_handle.await;
            let _ = inventory_handle.await;
            let _ = scm_inventory_handle.await;

            serve_result
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Generic periodic-tick loop shared by the autoflow-reconcile and
/// cron-tick background loops (T6, dogfood-autoflows). Mirrors the
/// sleep-vs-shutdown `tokio::select!` shape of [`run_bucket_poller`] /
/// [`run_resume_worker`], but takes the per-iteration unit of work as an
/// injected closure so the two concrete loops below can share one tested
/// implementation instead of hand-rolling the same interval/shutdown
/// plumbing twice.
///
/// When `enabled` is `false` the loop never starts (`tick` is never
/// called, not even once) — this is the `[cp]` config flag's off switch,
/// not a silent no-op: it's the documented way to disable a loop, logged
/// once at startup.
async fn run_periodic_tick<F, Fut>(
    loop_name: &'static str,
    enabled: bool,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
    mut tick: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if !enabled {
        tracing::info!(loop_name = %loop_name, "background loop disabled via config");
        return;
    }
    tracing::info!(
        loop_name = %loop_name,
        interval_secs = interval.as_secs(),
        "background loop active"
    );
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    tracing::info!(loop_name = %loop_name, "background loop shutting down");
                    break;
                }
                continue;
            }
        }
        tick().await;
    }
}

/// The IO action the gate sweep should take for a single run, decided by
/// the pure [`sweep_decision`] classifier and mapped to store calls by
/// [`run_gate_sweep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweepAction {
    /// Do nothing beyond the mandatory `expire_if_overdue` call the IO
    /// always makes for an `AwaitingApproval` run (which finalizes a
    /// `Fail`/default timeout, or no-ops when the run isn't overdue).
    Skip,
    /// The gate timed out with `on_timeout: approve`: `expire_if_overdue`
    /// leaves the record `AwaitingApproval` (untouched) and the IO spawns a
    /// detached `rupu workflow approve <id>` to auto-approve + resume.
    ExpireApprove,
    /// The gate timed out with `on_timeout: reject`: `expire_if_overdue`
    /// finalizes the run `Rejected` and the IO then runs the gate's
    /// `on_reject` cleanup chain (`build_reject_cleanup_opts` +
    /// `run_reject_cleanup`).
    ExpireThenCleanupReject,
    /// A `Running`/`Pending` run whose recorded local runner pid is dead:
    /// the IO calls `reap_if_orphaned` to finalize it `Failed`.
    Reap,
}

/// Pure per-run classifier for the cp-serve gate sweep (Plan 4). Split out
/// from the IO tick body [`run_gate_sweep`] so its truth table is unit
/// testable without a live store or daemon.
///
/// Contract split: for an `AwaitingApproval` run the IO layer ALWAYS calls
/// `expire_if_overdue` first (safe: it no-ops when the run isn't overdue,
/// and finalizes the `Fail`/default case on its own). This fn only
/// classifies the POST-expire action — hence `Fail`/`None`/not-expired all
/// map to `Skip` (the expire call already did the work). `is_remote` short
/// circuits to `Skip` for every status: a run owned by a remote host is
/// driven by that host's transport/sweep, and a dead *local* pid check is
/// meaningless for it (mirrors the resume worker's `remote_workers` guard).
fn sweep_decision(
    status: rupu_orchestrator::RunStatus,
    on_timeout: Option<rupu_orchestrator::TimeoutAction>,
    expired: bool,
    pid_alive: Option<bool>,
    is_remote: bool,
) -> SweepAction {
    use rupu_orchestrator::{RunStatus, TimeoutAction};
    if is_remote {
        return SweepAction::Skip;
    }
    match status {
        RunStatus::AwaitingApproval => {
            if !expired {
                return SweepAction::Skip;
            }
            match on_timeout {
                Some(TimeoutAction::Reject) => SweepAction::ExpireThenCleanupReject,
                Some(TimeoutAction::Approve) => SweepAction::ExpireApprove,
                // Fail is finalized inside the mandatory expire call; None
                // collapses to the same default. No extra post-action.
                Some(TimeoutAction::Fail) | None => SweepAction::Skip,
            }
        }
        RunStatus::Running | RunStatus::Pending => match pid_alive {
            Some(false) => SweepAction::Reap,
            // Alive, or unknown (no recorded pid): leave it be.
            _ => SweepAction::Skip,
        },
        _ => SweepAction::Skip,
    }
}

/// How often the bucket poller wakes to check for new result objects.
const BUCKET_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Background worker that polls each bucket host for completed result objects
/// and mirrors them into the central [`RunStore`] via [`rupu_cp::node::NodeMirror`].
///
/// This is the counterpart to the tunnel read-pump: instead of streaming events
/// over a WebSocket, the node writes artifacts into the shared object-store bucket
/// and this poller reads them back on a fixed interval.
///
/// A per-`(host_id, run_id)` [`HashSet<String>`] accumulates the keys that have
/// already been mirrored, so re-polling never double-appends.
async fn run_bucket_poller(
    store: Arc<RunStore>,
    hosts: rupu_workspace::HostStore,
    mut shutdown: watch::Receiver<bool>,
) {
    // Outer key: "<host_id>\x00<run_id>", value: set of consumed bucket keys.
    let mut consumed: HashMap<String, HashSet<String>> = HashMap::new();

    loop {
        tokio::select! {
            _ = tokio::time::sleep(BUCKET_POLL_INTERVAL) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    tracing::info!("bucket poller shutting down");
                    break;
                }
                continue;
            }
        }

        let bucket_hosts: Vec<rupu_workspace::Host> = hosts
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|h| matches!(h.transport, rupu_workspace::HostTransport::Bucket { .. }))
            .collect();

        for host in &bucket_hosts {
            let (url, prefix) = match &host.transport {
                rupu_workspace::HostTransport::Bucket { url, prefix } => {
                    (url.clone(), prefix.clone())
                }
                _ => continue,
            };

            let bucket = match ObjectStoreBucket::from_url(&url, prefix.as_deref()) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(
                        host_id = %host.id,
                        error = %e,
                        "bucket poller: failed to build bucket from url"
                    );
                    continue;
                }
            };

            let mirror = rupu_cp::node::NodeMirror::new(Arc::clone(&store));

            // Find in-flight runs attributed to this bucket host.
            let inflight: Vec<String> = match store.list() {
                Ok(runs) => runs
                    .into_iter()
                    .filter(|r| {
                        r.worker_id.as_deref() == Some(host.id.as_str()) && !r.status.is_terminal()
                    })
                    .map(|r| r.id)
                    .collect(),
                Err(e) => {
                    tracing::warn!(
                        host_id = %host.id,
                        error = %e,
                        "bucket poller: RunStore::list failed"
                    );
                    continue;
                }
            };

            for run_id in inflight {
                // Compound map key avoids collisions across hosts.
                let map_key = format!("{}\x00{}", host.id, run_id);

                let poll_result = {
                    let consumed_set = consumed.entry(map_key.clone()).or_default();
                    poll_bucket_run(&bucket, &mirror, &host.id, &run_id, consumed_set).await
                };

                match poll_result {
                    Ok(true) => {
                        tracing::info!(
                            host_id = %host.id,
                            run_id = %run_id,
                            "bucket poller: run finished, removing from tracking"
                        );
                        consumed.remove(&map_key);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(
                            host_id = %host.id,
                            run_id = %run_id,
                            error = %e,
                            "bucket poller: poll_bucket_run failed"
                        );
                    }
                }
            }
        }
    }
}

/// Background worker that finishes web-approved workflow gates.
///
/// When an operator approves a gate in the web UI, the run gets a
/// `resume_requested_at` marker but stays `AwaitingApproval` (the web
/// process has no execution runtime). This worker polls for marked runs,
/// claims each via a lease, then spawns a detached
/// `rupu workflow approve <run_id> [--mode <m>]` child process which does the
/// `store.approve` + in-process resume in ITS OWN process. Running the resume
/// as a separate, killable process means Cancel can stop it and a resume
/// crash can't take down `cp serve`. The marker and claim are cleared after a
/// successful spawn (the child now owns the run), and also on spawn failure so
/// a poisoned run is not retried forever.
async fn run_resume_worker(
    store: Arc<RunStore>,
    worker_id: String,
    hosts: rupu_workspace::HostStore,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(4)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    tracing::info!(worker_id = %worker_id, "resume worker shutting down");
                    break;
                }
                continue;
            }
        }

        let now = chrono::Utc::now();
        let pending = match store.list_pending_resume(now) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "resume worker: list_pending_resume failed");
                continue;
            }
        };

        // Defense-in-depth: never resume a run that belongs to a REMOTE host
        // (tunnel, ssh, or bucket); its real run lives on that host and is resumed via
        // the transport, not by this local worker. (Remote runs also never carry
        // the resume_requested_at marker, so this is belt-and-suspenders.)
        // KEY ASYMMETRY: a Tunnel run's worker_id is the node_id; an SSH run's
        // worker_id is the host record id (host_<ULID>); a Bucket run's worker_id
        // is also the host record id.
        let remote_workers: std::collections::HashSet<String> = hosts
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|h| match h.transport {
                rupu_workspace::HostTransport::Tunnel { node_id } => Some(node_id),
                rupu_workspace::HostTransport::Ssh { .. } => Some(h.id),
                rupu_workspace::HostTransport::Bucket { .. } => Some(h.id),
                _ => None,
            })
            .collect();

        for run in pending {
            if let Some(w) = run.worker_id.as_deref() {
                if remote_workers.contains(w) {
                    tracing::debug!(run_id = %run.id, worker = %w,
                        "resume worker: skipping remote-host run");
                    continue;
                }
            }
            // On the blocking pool: `claim_resume` takes the run lock.
            let claimed = {
                let (id, worker) = (run.id.clone(), worker_id.to_string());
                store
                    .blocking(move |s| s.claim_resume(&id, &worker, now))
                    .await
            };
            let claimed = match claimed {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(run_id = %run.id, error = %e, "resume worker: claim failed");
                    continue;
                }
            };
            if !claimed {
                // Another worker holds a live lease.
                continue;
            }
            tracing::info!(run_id = %run.id, worker_id = %worker_id, "resume worker: claimed run");

            // Spawn the resuming subprocess off-thread so claiming the next
            // run doesn't block on process creation. Move owned data in.
            // Which subcommand to spawn depends on the run's state as
            // `resume_one_run` reloads it (the listing is stale by then):
            // `workflow resume` for a `Paused` run (cooperative-pause
            // resume, T4 — it reads the persisted mid-step seeds via
            // `RunStore::read_paused_seeds`) and for one with recorded gate
            // decisions (spec §7: a web approve/reject records the decision
            // itself; the runner applies every one, or hands off to a runner
            // already executing the run); `workflow approve --gate` for a
            // marker an older binary set without recording its decision.
            let store = Arc::clone(&store);
            let run_id = run.id.clone();
            tokio::spawn(resume_one_run(store, run_id, None));
        }
    }
}

/// The `rupu workflow` subcommand the resume worker spawns for a pending
/// resume request on `run` — see the call site in [`run_resume_worker`].
fn resume_subcommand(run: &rupu_orchestrator::RunRecord) -> &'static str {
    if run.status == rupu_orchestrator::RunStatus::Paused || !run.gate_decisions.is_empty() {
        "resume"
    } else {
        "approve"
    }
}

/// The `rupu workflow approve|resume <run_id> …` the resume worker spawns
/// for a claimed run. Pure + independently testable (T5b-2b-i correctness
/// fix, spec §7): `gate` MUST come from the run's `resume_gate_id` MARKER
/// field, not live `awaiting_step_id` — a second concurrent approve request
/// can reorder the latter before this runs, but the marker is immutable once
/// written (see `resume_gate_id`'s doc on `RunRecord`) — and is only ever
/// used for the `approve` subcommand: a `Paused` resume (`workflow resume`)
/// has no gate concept.
///
/// Without `--gate` on a genuinely >1-gate run, `workflow approve` hits
/// `AmbiguousGate` and the detached child exits non-zero — but the caller
/// already cleared the marker on a successful SPAWN (not on the child's
/// eventual exit status, which it can't observe — the child is detached),
/// so a missing `--gate` here permanently strands the run
/// `AwaitingApproval` with every gate still parked. This was a real,
/// shipped bug (fixed as part of T5b-2b-i) — see
/// `resume_one_run_passes_the_markers_gate_id_to_the_spawned_approve_child`
/// for the regression test.
///
/// `workflow resume` always carries `--if-unfinished`: the child serves a
/// request made while the run was unfinished, so a run that finished before
/// the child loads it is refused instead of retried the way an operator's
/// `workflow resume` retries a failed, rejected or cancelled run.
fn resume_control(
    subcommand: &str,
    run_id: &str,
    gate: Option<&str>,
    mode: Option<&str>,
    approver: Option<&str>,
) -> Result<RunArgv, String> {
    let mode = mode
        .map(rupu_tools::PermissionMode::parse)
        .transpose()
        .map_err(|e| format!("the run's resume mode: {e}"))?;
    let run_id = run_id.to_string();
    Ok(RunArgv::WorkflowControl(match subcommand {
        // ISSUES.md I-82: `approver` carries the web-initiated approve's true
        // actor (persisted on the run's `resume_approver` marker by
        // `request_resume_approval`) across the process boundary so the
        // spawned child records it on the gate decision row instead of
        // falling back to `whoami::username()`. Approve-only, like `--gate`.
        "approve" => WorkflowControl::Approve {
            run_id,
            mode,
            gate: gate.map(str::to_string),
            approver: approver.map(str::to_string),
        },
        // The child serves a request made while the run was unfinished; a
        // run that finished since (its own runner completed it, a sweep
        // failed it, a cancel) is refused, never retried.
        "resume" => WorkflowControl::Resume {
            run_id,
            mode,
            if_unfinished: true,
            restart_interrupted: false,
        },
        other => return Err(format!("unknown resume subcommand `{other}`")),
    }))
}

/// `RunStore::clear_resume_if_marked_at` on the blocking pool (it takes
/// the run lock, whose bounded wait blocks its thread): consume the marker
/// the spawner read — `marked_at`, its `resume_requested_at`; `None` when
/// it took no marker as its own — and give back the claim; any other
/// marker on the run is kept, and only the claim is given back. What it
/// did is logged, a failure included, never propagated: the child owns the
/// run either way, and a leftover claim expires with its lease.
async fn give_back_resume(
    store: &rupu_orchestrator::RunStore,
    run_id: &str,
    marked_at: Option<chrono::DateTime<chrono::Utc>>,
    who: &'static str,
) {
    use rupu_orchestrator::runs::ResumeGiveBack;
    let id = run_id.to_string();
    match store
        .blocking(move |s| s.clear_resume_if_marked_at(&id, marked_at))
        .await
    {
        Ok(ResumeGiveBack::Cleared) => {
            tracing::info!(run_id = %run_id, "{who}: cleared the resume marker it read and released its claim");
        }
        Ok(ResumeGiveBack::ClaimReleased) if marked_at.is_none() => {
            tracing::info!(run_id = %run_id, "{who}: released its claim; it took no marker as its own, so any marker on the run stays for the resume worker");
        }
        Ok(ResumeGiveBack::ClaimReleased) => {
            tracing::info!(run_id = %run_id, "{who}: released its claim; the marker it read was replaced or consumed since, so any marker on the run now stays for the resume worker");
        }
        Ok(ResumeGiveBack::Cancelled) => {
            tracing::info!(run_id = %run_id, "{who}: the run is cancelled; its resume marker and claim are left as they are");
        }
        Err(e) => {
            tracing::warn!(run_id = %run_id, error = %e, "{who}: giving back the resume marker and claim failed");
        }
    }
}

/// Existing ordinary CP behavior is unchanged. Managed workflow control
/// must pass through admission and prove the recorded run's ownership.
fn spawn_workflow_control(
    exe: &std::path::Path,
    argv: RunArgv,
) -> std::io::Result<(
    std::process::Child,
    Option<rupu_runtime::spawn::ManagedChild>,
)> {
    if rupu_runtime::managed_work::Context::current()?.is_none() {
        return std::process::Command::new(exe)
            .args(argv.to_args())
            .spawn()
            .map(|child| (child, None));
    }
    let mut spec = rupu_runtime::spawn::SpawnSpec::new(exe, argv);
    spec.keep_child = true;
    let spawned = rupu_runtime::spawn::spawn_detached(spec)?;
    // A managed control command must match the current execution sidecar.
    // The journal stays unresolved if its exit observation is lost.
    let child = spawned
        .child
        .ok_or_else(|| std::io::Error::other("workflow control child was not retained"))?;
    Ok((child, spawned.managed))
}

/// Reap a child this process spawned and does not wait for — the resume
/// worker's `workflow resume` / `approve`, the gate sweep's hand-off and
/// decision runner — on a thread of its own, so it never stays a zombie:
/// a dropped `Child` is never waited on, and a zombie holds a slot against
/// the per-user process limit for as long as `cp serve` lives (one per
/// spawn), and its pid still reads as running to `pid_is_running` — to the
/// orphan reaper and the stranded-decision check alike — after it has
/// died. The exit is logged: a child that exited non-zero changed nothing
/// it was spawned for (its decisions stay recorded; the sweep re-requests a
/// runner after a lease), which is otherwise invisible from here.
fn reap_detached(
    child: std::process::Child,
    managed: Option<rupu_runtime::spawn::ManagedChild>,
    run_id: &str,
    what: &'static str,
) {
    let pid = child.id();
    let in_thread = run_id.to_string();
    let spawned = std::thread::Builder::new()
        .name(format!("reap-{pid}"))
        .spawn(move || {
            let run_id = in_thread;
            let mut child = child;
            let waited = child.wait();
            if waited.is_ok() {
                if let Some(owner) = managed {
                    if let Err(error) = owner.observe_exit() {
                        tracing::warn!(pid, %error, "managed workflow control exit could not be recorded");
                    }
                }
            }
            match waited {
                Ok(status) if status.success() => {
                    tracing::info!(run_id = %run_id, pid, "{what}: child exited cleanly");
                }
                Ok(status) => {
                    tracing::warn!(run_id = %run_id, pid, %status, "{what}: child exited without success; anything it was spawned for that is still pending stays on the record for the next attempt (a run that finished meanwhile has none)");
                }
                Err(e) => {
                    tracing::warn!(run_id = %run_id, pid, error = %e, "{what}: waiting for the child failed");
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(run_id = %run_id, pid, error = %e, "{what}: could not start the reaper thread; the child is left unreaped");
    }
}

/// Resolve + spawn the detached `rupu workflow <subcommand> <run_id> [...]`
/// child for ONE already-claimed run (the resume worker's per-run body,
/// extracted so tests can drive it directly instead of waiting out the
/// worker's 4s poll interval), then give its resume marker back
/// ([`give_back_resume`]) on either a successful spawn — the child now owns
/// the run and is reaped when it exits ([`reap_detached`]); a child that
/// then fails leaves its decisions recorded, and the gate sweep asks for a
/// runner again once a lease has passed — or a failed one: the marker is
/// consumed so the same spawn is not retried every 4s, and a run with
/// recorded decisions is retried by the sweep's re-request, once per lease.
///
/// Reloads the run first — the listing is stale by now — and takes
/// everything from that reload: the subcommand ([`resume_subcommand`]: a
/// decision recorded on the run since the listing makes it a `workflow
/// resume`, which `approve` would refuse as already decided), the
/// requested resume mode AND the targeted gate (T5b-2b-i) from the run's
/// marker fields (`resume_mode`/`resume_gate_id`), then hands off to
/// [`resume_control`]. A marker gone by the reload — consumed between
/// the listing and the claim, by another spawner or the `workflow resume`
/// it asked for — spawns nothing: the claim is given back and that is all.
/// The clear afterwards is for the marker read here only
/// ([`give_back_resume`]): a decision recorded between this look and the
/// clear wrote a newer marker the child was not spawned for, which is kept
/// for the next tick. `exe_override` lets tests point at a fake
/// executable instead of `std::env::current_exe()` (the production
/// default, used when `None`) — e.g. a capture script that records its
/// argv, so a test can assert on the EXACT argv the real `rupu` binary
/// would have received, rather than just on marker-field plumbing.
async fn resume_one_run(
    store: Arc<RunStore>,
    run_id: String,
    exe_override: Option<std::path::PathBuf>,
) {
    let loaded = match store.load(&run_id) {
        Ok(record) => record,
        Err(e) => {
            tracing::warn!(run_id = %run_id, error = %e, "resume worker: could not reload the claimed run; giving the claim back");
            give_back_resume(&store, &run_id, None, "resume worker").await;
            return;
        }
    };
    let Some(marked_at) = loaded.resume_requested_at else {
        tracing::info!(run_id = %run_id, "resume worker: the marker it listed is gone, consumed since; nothing to spawn");
        give_back_resume(&store, &run_id, None, "resume worker").await;
        return;
    };
    let marked_at = Some(marked_at);
    let subcommand = resume_subcommand(&loaded);
    let mode = loaded.resume_mode.clone();
    let gate = loaded.resume_gate_id.clone();
    let approver = loaded.resume_approver.clone();

    let exe = match exe_override {
        Some(p) => p,
        None => match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(run_id = %run_id, error = %e, "resume worker: cannot resolve current exe; clearing marker");
                give_back_resume(&store, &run_id, marked_at, "resume worker").await;
                return;
            }
        },
    };

    let argv = match resume_control(
        subcommand,
        &run_id,
        gate.as_deref(),
        mode.as_deref(),
        approver.as_deref(),
    ) {
        Ok(argv) => argv,
        Err(e) => {
            tracing::error!(run_id = %run_id, subcommand, error = %e, "resume worker: cannot build the workflow command; clearing marker");
            give_back_resume(&store, &run_id, marked_at, "resume worker").await;
            return;
        }
    };

    match spawn_workflow_control(&exe, argv) {
        Ok((child, managed)) => {
            // Detached: not awaited here. The child now owns the run and is
            // reaped on its own thread when it exits; the marker is given
            // back so it is not re-claimed.
            tracing::info!(run_id = %run_id, subcommand, "spawned workflow subprocess to resume");
            reap_detached(child, managed, &run_id, "resume worker");
            give_back_resume(&store, &run_id, marked_at, "resume worker").await;
        }
        Err(e) => {
            // The marker is consumed so this spawn is not retried every
            // 4s; a run with recorded decisions is retried by the sweep's
            // re-request, once per lease.
            tracing::error!(run_id = %run_id, subcommand, error = %e, "resume worker: spawn workflow subprocess failed; clearing marker");
            give_back_resume(&store, &run_id, marked_at, "resume worker").await;
        }
    }
}

/// The sweep's `on_timeout: approve` hand-off for one gate: claim the
/// resume lease and spawn a detached `rupu workflow approve <run_id>
/// --gate <gate_step_id>`, which re-resolves the policy and does the
/// approve + in-process resume in its own killable process (mirrors the
/// resume worker's detached spawn). `--gate` targets exactly the timed-out
/// gate — required once >1 gate can be parked (a bare `approve` would hit
/// `AmbiguousGate` if a sibling is still parked), harmless for the
/// sole-gate case.
///
/// Run only once the run's whole gate loop is done, every sibling's reject
/// and its `on_reject` cleanup included: the child reads
/// `step_results.jsonl` as it starts, and a sibling gate's `rejected`
/// result is written only by that cleanup — a child started earlier would
/// find no result for the sibling, re-park it with a fresh timeout, run its
/// cleanup chain a second time on the next timeout and end the run
/// `Rejected`. So `[approve, reject]` behaves exactly like `[reject,
/// approve]`.
///
/// The loop's decision is stale by then: the run and the gate are
/// re-checked from the disk first, and a hand-off whose run is no longer
/// `AwaitingApproval` or whose gate is no longer parked (approved
/// meanwhile — a web marker the resume worker consumed, a CLI approve) is
/// skipped: no claim, no spawn, and no `clear_resume` that would wipe a
/// marker written since. The child's own `approve_gate`, under the run
/// lock, is the authoritative check.
///
/// The claim (via [`RunStore::claim_resume`]) guards against the SAME run
/// also being picked up by the web-approve `run_resume_worker` — both
/// paths race on the same lease field regardless of which one requested
/// the resume, so whichever claims first wins and the other backs off.
///
/// `true` when it spawned the child: the run then has a runner on its way,
/// which applies every decision recorded on it.
async fn hand_off_timed_out_approve(
    store: &Arc<RunStore>,
    exe: &std::path::Path,
    worker_id: &str,
    run_id: &str,
    gate_step_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let fresh = match store.load(run_id) {
        Ok(rec) => rec,
        Err(e) => {
            tracing::warn!(run_id = %run_id, gate = %gate_step_id, error = %e, "gate sweep: could not reload the run for its on_timeout=approve hand-off");
            return false;
        }
    };
    if fresh.status != rupu_orchestrator::RunStatus::AwaitingApproval {
        tracing::info!(run_id = %run_id, gate = %gate_step_id, status = fresh.status.as_str(), "gate sweep: run no longer awaiting approval; nothing to hand off");
        return false;
    }
    if !fresh
        .awaiting_gates()
        .iter()
        .any(|g| g.step_id == gate_step_id)
    {
        tracing::info!(run_id = %run_id, gate = %gate_step_id, "gate sweep: gate no longer parked (approved meanwhile); nothing to hand off");
        return false;
    }
    let claimed = {
        let (id, worker) = (run_id.to_string(), worker_id.to_string());
        store
            .blocking(move |s| s.claim_resume(&id, &worker, now))
            .await
    };
    let claimed = match claimed {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(run_id = %run_id, error = %e, "gate sweep: claim_resume failed");
            return false;
        }
    };
    if !claimed {
        tracing::info!(run_id = %run_id, "gate-sweep: approve already claimed for run_id, skipping");
        return false;
    }
    // The pending marker is this gate's when it names it — or names no
    // gate while this gate is the run's sole parked gate: a gate-less
    // approve is refused on a multi-gate run, so the sole gate is the only
    // one it can be for (a marker an older binary set without recording
    // its decision; the gate is still parked). A web approve of a sibling
    // belongs to the resume worker, which has not consumed it yet (it
    // polls every 4s) although the CP already answered 200: this child
    // gets neither its mode nor its approver, and the spawn below gives
    // back only the lease the sweep took — the marker stays for the
    // worker. A marker written after this look is not this gate's either
    // way: post-#706 it comes with its decision recorded, which the
    // child's `approve_gate` refuses as already decided, so the worker's
    // runner has to apply it.
    let marker_is_this_gate = fresh.resume_requested_at.is_some()
        && match fresh.resume_gate_id.as_deref() {
            Some(named) => named == gate_step_id,
            None => fresh.awaiting_gates().len() == 1,
        };
    let mode = fresh.resume_mode.as_deref().filter(|_| marker_is_this_gate);
    let spawned = resume_control("approve", run_id, Some(gate_step_id), mode, None)
        .map_err(std::io::Error::other)
        .and_then(|argv| spawn_workflow_control(exe, argv));
    match spawned {
        Ok((child, managed)) => {
            tracing::info!(run_id = %run_id, gate = %gate_step_id, "gate sweep: on_timeout=approve → spawned detached workflow approve");
            reap_detached(child, managed, run_id, "gate sweep");
            // The detached child now owns approving THIS gate: its
            // `approve_gate` removes `gate_step_id` from `awaiting` under
            // the run lock. The marker for this gate is consumed exactly
            // like the resume worker consumes one after its own spawn —
            // under the lock, and only while it is still the marker read
            // above; any other marker (a sibling's, or one written since
            // the look) is left, and only the claim is released.
            let marked_at = fresh.resume_requested_at.filter(|_| marker_is_this_gate);
            give_back_resume(store, run_id, marked_at, "gate sweep").await;
            true
        }
        Err(e) => {
            // I-43: deliberately do NOT clear_resume here. No child was
            // spawned to own the run, so if we cleared the claim, the very
            // next sweep tick would see a free lease and re-spawn
            // immediately — for a permanently-failing spawn (bad exe path,
            // exhausted process table, etc.) that re-spawns forever at the
            // sweep's cadence (default 60s) with no backoff, since nothing
            // else ever moves the run out of `AwaitingApproval`. Leaving
            // the claim in place reuses the SAME `RESUME_LEASE` TTL
            // `claim_resume` already enforces for the web-approve race (5
            // minutes) as a backoff: the next reclaim attempt (this sweep
            // or the resume worker) waits for the lease to go stale rather
            // than retrying every tick. The gate itself stays genuinely
            // parked on disk either way.
            tracing::error!(run_id = %run_id, gate = %gate_step_id, error = %e, "gate sweep: failed to spawn workflow approve for on_timeout=approve; leaving resume claim in place to back off retries");
            false
        }
    }
}

/// One pass of the cp-serve gate sweep (Plan 4). For every run in the
/// store it classifies the needed action via [`sweep_decision`] and maps it
/// to store IO:
///
/// * `AwaitingApproval` (non-remote): for each parked gate, resolve its
///   `on_timeout`, call `expire_gate_if_overdue` (finalizes the
///   `Fail`/default timeout, rejects the gate for `reject`, or no-ops when
///   not overdue), then — per the decision — run the `on_reject` cleanup
///   chain (`on_timeout: reject`) right there, or note the gate for an
///   `on_timeout: approve` hand-off. The hand-offs — a claim of the resume
///   lease and a detached `rupu workflow approve <id> --gate <gate>` —
///   run only after that run's whole gate loop, so every sibling's reject
///   and cleanup is on disk before the child reads `step_results.jsonl`,
///   and only for a gate still parked by then (see
///   [`hand_off_timed_out_approve`]).
/// * `Running`/`Pending` (non-remote) with a dead recorded runner pid:
///   `reap_if_orphaned` finalizes it `Failed`.
///
/// Best-effort/fail-closed: every skip and every per-run error is logged and
/// swallowed (`continue`) — one poisoned run never aborts the sweep. Runs
/// owned by a remote host are skipped entirely (mirrors the resume worker's
/// `remote_workers` guard); their real runner lives on another host.
///
/// `global` is the rupu home `store` lives under (`<global>/runs`), handed
/// to the reject cleanups' opts rebuild (see
/// [`crate::resume::build_reject_cleanup_opts`]).
async fn run_gate_sweep(
    store: Arc<RunStore>,
    hosts: rupu_workspace::HostStore,
    exe: std::path::PathBuf,
    worker_id: String,
    global: std::path::PathBuf,
) {
    let now = chrono::Utc::now();

    // Same remote-owner guard the resume worker uses: a run whose worker_id
    // names a remote host (tunnel node_id / ssh host id / bucket host id) is
    // driven by that host, not by this local sweep.
    let remote_workers: HashSet<String> = hosts
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|h| match h.transport {
            rupu_workspace::HostTransport::Tunnel { node_id } => Some(node_id),
            rupu_workspace::HostTransport::Ssh { .. } => Some(h.id),
            rupu_workspace::HostTransport::Bucket { .. } => Some(h.id),
            _ => None,
        })
        .collect();

    let runs = match store.list() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "gate sweep: RunStore::list failed");
            return;
        }
    };

    for mut rec in runs {
        let run_id = rec.id.clone();
        let is_remote = rec
            .worker_id
            .as_deref()
            .map(|w| remote_workers.contains(w))
            .unwrap_or(false);

        match rec.status {
            rupu_orchestrator::RunStatus::AwaitingApproval => {
                if is_remote {
                    tracing::debug!(run_id = %run_id, "gate sweep: skipping remote-host awaiting run");
                    continue;
                }
                // Task 5b-2a (spec §7/§8): iterate the FULL awaiting set —
                // one element for a legacy/single-gate run (see
                // `awaiting_gates`'s normalization), several for a genuine
                // multi-gate DAG run — so each gate's OWN `on_timeout`
                // policy resolves independently rather than assuming "the
                // sole/first gate". Snapshotted before the loop: a `Fail`
                // action on one gate finalizes the WHOLE run
                // (`expire_gate_if_overdue`'s doc), which must stop this
                // loop from touching sibling gates that no longer exist on
                // a terminal record.
                let gates_snapshot = rec.awaiting_gates();
                // `on_timeout: approve` gates are handed off only after this
                // run's whole loop (see `hand_off_timed_out_approve`).
                let mut handoffs: Vec<String> = Vec::new();
                for gate in gates_snapshot {
                    if rec.status != rupu_orchestrator::RunStatus::AwaitingApproval {
                        break;
                    }
                    let expired = gate.expires_at.is_some_and(|exp| now > exp);
                    // Cheap short-circuit: a gate that isn't overdue yet
                    // needs no snapshot read / expire call (the decision
                    // would be `Skip`).
                    if !expired {
                        continue;
                    }
                    let gate_step_id = gate.step_id.clone();
                    let on_timeout = store.resolve_gate_timeout_for(&rec, &gate_step_id);
                    let decision = sweep_decision(rec.status, on_timeout, expired, None, is_remote);
                    // Decided under the run lock against the record as it
                    // is on disk (`rec` comes back refreshed) — on the
                    // blocking pool, since the lock wait blocks its thread.
                    let expire_res = {
                        let (mut listed, gate) = (rec.clone(), gate_step_id.clone());
                        store
                            .blocking(move |s| {
                                s.expire_gate_if_overdue(&mut listed, &gate, now, on_timeout)
                                    .map(|o| (o, listed))
                            })
                            .await
                    };
                    let outcome = match expire_res {
                        Ok((o, fresh)) => {
                            rec = fresh;
                            o
                        }
                        Err(e) => {
                            tracing::warn!(run_id = %run_id, gate = %gate_step_id, error = %e, "gate sweep: expire_gate_if_overdue failed");
                            continue;
                        }
                    };
                    match decision {
                        SweepAction::Skip => {
                            // Not overdue, or Fail/default already finalized
                            // inside the expire call.
                            if matches!(outcome, Some(rupu_orchestrator::TimeoutAction::Fail)) {
                                tracing::info!(run_id = %run_id, gate = %gate_step_id, "gate sweep: gate timed out → run failed");
                            }
                        }
                        SweepAction::ExpireApprove => {
                            // Only on the fresh decision. `None` means the
                            // gate is no longer parked and overdue on disk
                            // (approved, rejected or resumed since the
                            // listing): nothing to hand off — and nothing
                            // to claim or clear, since a claim + clear here
                            // would wipe a marker written since, such as a
                            // web approve of a sibling the resume worker
                            // has not picked up yet.
                            if !matches!(outcome, Some(rupu_orchestrator::TimeoutAction::Approve)) {
                                tracing::info!(run_id = %run_id, gate = %gate_step_id, ?outcome, "gate sweep: gate no longer parked for its on_timeout=approve; nothing to hand off");
                                continue;
                            }
                            // Deferred to after this run's gate loop (see
                            // `hand_off_timed_out_approve`): the detached
                            // child reads `step_results.jsonl` as it starts,
                            // and a sibling's reject later in this pass
                            // writes its rejected result only in its
                            // cleanup.
                            handoffs.push(gate_step_id);
                        }
                        SweepAction::ExpireThenCleanupReject => {
                            // expire_gate_if_overdue removed THIS gate from
                            // the set. On a path-scoped (DAG) run it recorded
                            // the rejection for a runner (spec §7): spawn one,
                            // which prunes only this gate's path, runs its
                            // `on_reject` chain, and carries on with every
                            // other path. On a legacy single-cursor run it
                            // finalized the run Rejected: run the same
                            // on_reject cleanup chain the CLI reject path
                            // runs, here.
                            if !matches!(outcome, Some(rupu_orchestrator::TimeoutAction::Reject)) {
                                tracing::warn!(run_id = %run_id, gate = %gate_step_id, "gate sweep: expected reject outcome for on_timeout=reject but got {outcome:?}; skipping cleanup");
                                continue;
                            }
                            if rec.pending_decision(&gate_step_id).is_some() {
                                spawn_decision_runner(&store, &exe, &worker_id, &rec, now).await;
                                continue;
                            }
                            let reason = rec.error_message.clone().unwrap_or_else(|| {
                                "gate timed out (on_timeout: reject)".to_string()
                            });
                            tracing::info!(run_id = %run_id, step_id = %gate_step_id, "gate sweep: on_timeout=reject → gate auto-rejected; running on_reject cleanup");
                            // I-36: run this unconditionally — an empty
                            // `on_reject:` chain must still record the
                            // gate's rejected decision (see the identical
                            // fix in the CLI `reject` command). No operator
                            // is involved in this autonomous, timeout-driven
                            // path, so `approver` is `None`.
                            match crate::resume::build_reject_cleanup_opts(
                                &store,
                                &global,
                                &run_id,
                                &gate_step_id,
                                &reason,
                                rec.resume_mode.as_deref(),
                            )
                            .await
                            {
                                Ok((opts, chain_len)) => {
                                    match rupu_orchestrator::runner::run_reject_cleanup(
                                        opts,
                                        &gate_step_id,
                                        &reason,
                                        "timeout",
                                        None,
                                    )
                                    .await
                                    {
                                        Ok(()) => {
                                            tracing::info!(run_id = %run_id, gate = %gate_step_id, chain_len, "gate sweep: on_reject cleanup chain executed");
                                        }
                                        Err(e) => {
                                            tracing::warn!(run_id = %run_id, gate = %gate_step_id, error = %e, "gate sweep: on_reject cleanup chain errored (gate already rejected)");
                                        }
                                    }
                                }
                                Err(e) => {
                                    // The gate is already rejected on disk:
                                    // record the decision now, without the
                                    // chain — a run resumed without that
                                    // result would re-park the gate with a
                                    // fresh timeout — and leave the chain
                                    // to a later tick. The run is finalized
                                    // `Rejected` (a legacy single-cursor
                                    // run parks one gate at a time), so the
                                    // cleanup-pending marker (I-35) hands
                                    // the chain to this sweep's `Rejected`
                                    // arm, which retries it every tick
                                    // until it can be built (the config is
                                    // fixed) and writes no second row
                                    // (`run_reject_cleanup` skips a gate
                                    // result already on disk).
                                    tracing::warn!(run_id = %run_id, gate = %gate_step_id, error = %e, "gate sweep: could not build on_reject cleanup opts (gate already rejected); recording the gate's rejected result now and leaving its chain for a later tick");
                                    if let Err(re) = rupu_orchestrator::runner::record_gate_decision(
                                        &store,
                                        &run_id,
                                        &gate_step_id,
                                        "rejected",
                                        "timeout",
                                        None,
                                        Some(&reason),
                                    ) {
                                        tracing::warn!(run_id = %run_id, gate = %gate_step_id, error = %re, "gate sweep: could not record the rejected gate's result");
                                    }
                                    if rec.status == rupu_orchestrator::RunStatus::Rejected {
                                        let marker = rupu_orchestrator::runs::RejectCleanupMarker {
                                            step_id: gate_step_id.clone(),
                                            reason: reason.clone(),
                                            via: "timeout".to_string(),
                                            approver: None,
                                            requested_at: now,
                                        };
                                        let id = run_id.clone();
                                        let marked = store
                                            .blocking(move |s| {
                                                s.modify_unless_cancelled(&id, |r| {
                                                    r.reject_cleanup_pending = Some(marker);
                                                    true
                                                })
                                            })
                                            .await;
                                        if let Err(me) = marked {
                                            tracing::warn!(run_id = %run_id, gate = %gate_step_id, error = %me, "gate sweep: could not leave the on_reject cleanup-pending marker; the chain is lost");
                                        }
                                    }
                                }
                            }
                        }
                        SweepAction::Reap => {
                            tracing::warn!(run_id = %run_id, gate = %gate_step_id, "gate sweep: unexpected Reap decision for AwaitingApproval run; skipping");
                        }
                    }
                }
                // Every sibling's reject and its cleanup are done: the
                // children now read a `step_results.jsonl` that holds them.
                let mut handed_off = false;
                for gate_step_id in handoffs {
                    handed_off |= hand_off_timed_out_approve(
                        &store,
                        &exe,
                        &worker_id,
                        &run_id,
                        &gate_step_id,
                        now,
                    )
                    .await;
                }
                // A decision recorded on a still-parked run (a sibling's)
                // that no runner is applying — unless a gate was handed off
                // just now: that child becomes the run's runner and applies
                // every recorded decision, so a re-request on top would
                // only have the resume worker spawn a redundant `workflow
                // resume` that hands off at once.
                if !handed_off {
                    rerequest_runner_if_stranded(&store, &rec, now).await;
                }
            }
            rupu_orchestrator::RunStatus::Running | rupu_orchestrator::RunStatus::Pending => {
                let pid_alive = rec.runner_pid.map(rupu_orchestrator::runs::pid_is_running);
                let decision = sweep_decision(rec.status, None, false, pid_alive, is_remote);
                match decision {
                    SweepAction::Reap => {
                        // Re-decided under the run lock, on the blocking
                        // pool (the lock wait blocks its thread): a cancel
                        // that landed since the list was taken is preserved.
                        let mut listed = rec.clone();
                        let reaped = store
                            .blocking(move |s| s.reap_if_orphaned(&mut listed, now))
                            .await;
                        match reaped {
                            Ok(true) => {
                                tracing::warn!(run_id = %run_id, "gate sweep: reaped orphaned run (runner pid dead)");
                            }
                            Ok(false) => {}
                            Err(e) => {
                                tracing::warn!(run_id = %run_id, error = %e, "gate sweep: reap_if_orphaned failed");
                            }
                        }
                    }
                    _ => {
                        if is_remote {
                            tracing::debug!(run_id = %run_id, "gate sweep: skipping remote-host in-flight run");
                        } else {
                            // A decision recorded on the run (its last
                            // parked gate's) that no runner is applying.
                            rerequest_runner_if_stranded(&store, &rec, now).await;
                        }
                    }
                }
            }
            // I-35: a `Rejected` run whose reject/cancel had no workflow
            // runtime of its own to run the chain synchronously (CP web,
            // `LocalHostConnector`/`HttpHostConnector`, the rupu-app
            // desktop executor, and `RunStore::cancel` — see
            // `RunRecord::reject_cleanup_pending`'s doc) leaves the marker
            // set; this arm is the deferred worker for it, mirroring the
            // resume worker's marker-and-sweep shape for the approve side.
            // Matches on the MARKER (via `list_reject_cleanup_pending`'s
            // same filter, re-checked here per-run since this loop already
            // iterates every run), never on `status == Rejected` alone —
            // a run whose chain already ran keeps that status forever but
            // has no marker, so it's a cheap no-op below rather than a
            // repeat of the chain.
            rupu_orchestrator::RunStatus::Rejected => {
                if is_remote {
                    tracing::debug!(run_id = %run_id, "gate sweep: skipping remote-host rejected run");
                    continue;
                }
                let Some(marker) = rec.reject_cleanup_pending.clone() else {
                    continue;
                };
                tracing::info!(run_id = %run_id, step_id = %marker.step_id, "gate sweep: running deferred on_reject cleanup (I-35)");
                match crate::resume::build_reject_cleanup_opts(
                    &store,
                    &global,
                    &run_id,
                    &marker.step_id,
                    &marker.reason,
                    rec.resume_mode.as_deref(),
                )
                .await
                {
                    Ok((opts, chain_len)) => {
                        match rupu_orchestrator::runner::run_reject_cleanup(
                            opts,
                            &marker.step_id,
                            &marker.reason,
                            &marker.via,
                            marker.approver.as_deref(),
                        )
                        .await
                        {
                            Ok(()) => {
                                tracing::info!(run_id = %run_id, step_id = %marker.step_id, chain_len, "gate sweep: deferred on_reject cleanup executed");
                                let cleared = {
                                    let id = run_id.clone();
                                    store.blocking(move |s| s.clear_reject_cleanup(&id)).await
                                };
                                if let Err(e) = cleared {
                                    tracing::warn!(run_id = %run_id, error = %e, "gate sweep: clear_reject_cleanup failed");
                                }
                            }
                            Err(e) => {
                                tracing::warn!(run_id = %run_id, error = %e, "gate sweep: deferred on_reject cleanup chain errored; marker left set, will retry next tick");
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(run_id = %run_id, error = %e, "gate sweep: could not build deferred on_reject cleanup opts; marker left set, will retry next tick");
                    }
                }
            }
            _ => {}
        }
    }
}

/// Start a detached `rupu workflow resume <id>` to apply the gate decisions
/// recorded on `rec` (spec §7) — the gate sweep's `on_timeout: reject` on a
/// path-scoped run. Claims the resume lease first, exactly like the
/// `ExpireApprove` arm, so the resume worker doesn't also spawn one for the
/// same run; a runner already executing the run makes the spawned one hand
/// off.
async fn spawn_decision_runner(
    store: &RunStore,
    exe: &std::path::Path,
    worker_id: &str,
    rec: &rupu_orchestrator::RunRecord,
    now: chrono::DateTime<chrono::Utc>,
) {
    let run_id = rec.id.as_str();
    // On the blocking pool: the lease writers take the run lock.
    let claimed = {
        let (id, worker) = (run_id.to_string(), worker_id.to_string());
        store
            .blocking(move |s| s.claim_resume(&id, &worker, now))
            .await
    };
    match claimed {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(run_id = %run_id, "gate sweep: resume already claimed for run; skipping");
            return;
        }
        Err(e) => {
            tracing::warn!(run_id = %run_id, error = %e, "gate sweep: claim_resume failed");
            return;
        }
    }
    // `--if-unfinished`: a run that finished before the child loads it is
    // refused, never retried (see `resume_control`).
    let argv = match resume_control("resume", run_id, None, rec.resume_mode.as_deref(), None) {
        Ok(argv) => argv,
        Err(e) => {
            tracing::error!(run_id = %run_id, error = %e, "gate sweep: cannot build the workflow resume command");
            give_back_resume(store, run_id, rec.resume_requested_at, "gate sweep").await;
            return;
        }
    };
    match spawn_workflow_control(exe, argv) {
        Ok((child, managed)) => {
            tracing::info!(run_id = %run_id, "gate sweep: on_timeout=reject → spawned detached workflow resume");
            reap_detached(child, managed, run_id, "gate sweep");
            // The marker read with `rec` (if any) is consumed; one written
            // since — a web decision on a sibling — stays for the resume
            // worker, and only the claim is given back.
            give_back_resume(store, run_id, rec.resume_requested_at, "gate sweep").await;
        }
        Err(e) => {
            // As the `ExpireApprove` arm (I-43): leave the claim in place —
            // its lease is the retry backoff; the decision stays recorded.
            tracing::error!(run_id = %run_id, error = %e, "gate sweep: failed to spawn workflow resume; leaving resume claim in place to back off retries");
        }
    }
}

/// Ask the resume worker for a runner for `rec`'s recorded gate decisions
/// when no runner is applying them
/// ([`RunStore::request_runner_for_stranded_decisions`]): the `workflow
/// resume` a spawner started for them died before it claimed the run (its
/// own rebuild failed — a config that did not parse), or a live runner
/// crashed on a run still parked at a sibling. The marker a spawner consumes
/// at its spawn is what asked for that runner; the decisions outlive it, so
/// this re-asks once a runner's grace (`RESUME_LEASE`) has passed, every
/// tick until one takes the run. Decided under the run lock, on the blocking
/// pool; `rec` (the listing) only spares runs with nothing to re-request the
/// lock.
async fn rerequest_runner_if_stranded(
    store: &RunStore,
    rec: &rupu_orchestrator::RunRecord,
    now: chrono::DateTime<chrono::Utc>,
) {
    if rec.gate_decisions.is_empty() || rec.resume_requested_at.is_some() {
        return;
    }
    let id = rec.id.clone();
    match store
        .blocking(move |s| s.request_runner_for_stranded_decisions(&id, now))
        .await
    {
        Ok(true) => {
            tracing::warn!(run_id = %rec.id, decisions = rec.gate_decisions.len(), "gate sweep: gate decisions recorded on the run with no runner applying them; asked the resume worker for one");
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(run_id = %rec.id, error = %e, "gate sweep: could not re-request a runner for the run's recorded gate decisions");
        }
    }
}

/// Whether the ASN table should be refreshed right now.
///
/// Pure so the policy is testable without a network or a timer: `false`
/// when auto-refresh is off in config, otherwise delegates staleness to
/// `rupu_netflow::asn::is_stale` (missing / unreadable / stale mtime / a
/// zero-day interval all count as stale).
pub(crate) fn should_refresh_asn(cfg: &rupu_config::NetflowConfig, path: &std::path::Path) -> bool {
    cfg.asn_auto_refresh && rupu_netflow::asn::is_stale(path, cfg.asn_refresh_interval_days)
}

/// Whether the shared gate-sweep/ASN-refresh background loop should run at
/// all in this process.
///
/// Deliberately NOT `cp.gate_sweep_enabled` alone: the loop drives two
/// independent things (gate-timeout enforcement and ASN auto-refresh), and
/// an operator who disables the former while leaving the latter on — the
/// default for both — must still get refresh ticks. `cp.gate_sweep_enabled`
/// separately gates whether `run_gate_sweep` itself executes inside the
/// tick body; `should_refresh_asn` remains the sole authority over whether
/// an ASN refresh actually fires on a given tick.
pub(crate) fn sweep_loop_enabled(
    cp: &rupu_config::CpConfig,
    netflow: &rupu_config::NetflowConfig,
) -> bool {
    cp.gate_sweep_enabled || netflow.asn_auto_refresh
}

/// Whether the shared sweep tick runs at all: any of its duties is on — the
/// gate sweep or ASN refresh ([`sweep_loop_enabled`]) or the agentiflow orphan
/// reaper (`[agentiflow].reaper_enabled`). The tick gates each duty again, so
/// this only decides whether the loop exists; with every duty off it does not.
pub(crate) fn sweep_or_reaper_enabled(
    cp: &rupu_config::CpConfig,
    netflow: &rupu_config::NetflowConfig,
    agentiflow: &rupu_config::AgentiflowConfig,
) -> bool {
    sweep_loop_enabled(cp, netflow) || agentiflow.reaper_enabled
}

/// Process-wide single-flight guard for the ASN refresh spawned from the
/// gate-sweep tick. `should_refresh_asn` only observes on-disk mtime, so a
/// download that stalls past one tick interval (the netflow HTTP client
/// sets no request timeout) would otherwise look stale again on the next
/// tick and get refreshed a second time concurrently. `AsnTable::write`'s
/// intermediate file is a FIXED `<path>.db.tmp`, not a per-call unique
/// name, so two concurrent refreshes racing to write it is a genuine data
/// race, not merely wasted bandwidth.
static ASN_REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Attempts to claim a single-flight guard so at most one ASN refresh is
/// ever in flight at a time. Returns `true` if this call claimed it (the
/// caller may proceed and MUST clear the guard — via
/// `guard.store(false, Ordering::Release)` — when the refresh finishes, on
/// BOTH the success and failure path; clearing only on success would let a
/// failed refresh wedge the guard shut forever). Returns `false` if a
/// refresh is already in flight.
///
/// Generic over the guard so it is unit-testable against a fresh local
/// `AtomicBool`, without touching the process-wide [`ASN_REFRESH_IN_FLIGHT`].
pub(crate) fn try_claim_asn_refresh(guard: &AtomicBool) -> bool {
    guard
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::{
        give_back_resume, hand_off_timed_out_approve, resume_control, resume_one_run,
        resume_subcommand, run_gate_sweep, run_periodic_tick, should_refresh_asn, sweep_decision,
        sweep_loop_enabled, sweep_or_reaper_enabled, try_claim_asn_refresh, SweepAction,
    };
    use rupu_orchestrator::{RunStatus, TimeoutAction};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use crate::test_support::exec_ready_script;

    // ── T5b-2b-i correctness fix: the resume worker's gate-id round-trip ──

    /// [`resume_control`], rendered.
    fn build_resume_argv(
        subcommand: &str,
        run_id: &str,
        gate: Option<&str>,
        mode: Option<&str>,
        approver: Option<&str>,
    ) -> Vec<String> {
        resume_control(subcommand, run_id, gate, mode, approver)
            .unwrap()
            .to_args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn resume_control_refuses_a_junk_mode_or_subcommand() {
        assert!(resume_control("approve", "run_x", None, Some("yolo"), None).is_err());
        assert!(resume_control("reject", "run_x", None, None, None).is_err());
    }

    #[test]
    fn build_resume_argv_includes_gate_only_for_approve_when_present() {
        // The bug: on a >1-gate run, the worker used to omit `--gate`
        // entirely, so the spawned `workflow approve` hit `AmbiguousGate`
        // and exited non-zero while the marker had already been cleared —
        // permanently stranding the run `AwaitingApproval` with every gate
        // still parked. `--gate` must be present whenever a gate id was
        // resolved AND the subcommand is `approve`.
        assert_eq!(
            build_resume_argv("approve", "run_x", Some("gate_b"), None, None),
            vec!["workflow", "approve", "run_x", "--gate", "gate_b"],
        );
        // Legacy/sole-gate marker (no gate id resolved) — back-compat,
        // `--gate` omitted exactly like before this field existed.
        assert_eq!(
            build_resume_argv("approve", "run_x", None, None, None),
            vec!["workflow", "approve", "run_x"],
        );
        // `--mode` composes with `--gate`.
        assert_eq!(
            build_resume_argv("approve", "run_x", Some("gate_b"), Some("bypass"), None),
            vec!["workflow", "approve", "run_x", "--gate", "gate_b", "--mode", "bypass"],
        );
        // `workflow resume` (a cooperative-pause resume) has no gate
        // concept — `--gate` must never appear even if `gate` is `Some`
        // (e.g. a stale marker field left over from a different flow).
        // It serves the request only while the run is unfinished.
        assert_eq!(
            build_resume_argv("resume", "run_x", Some("gate_b"), None, None),
            vec!["workflow", "resume", "run_x", "--if-unfinished"],
        );
        assert_eq!(
            build_resume_argv("resume", "run_x", None, Some("bypass"), None),
            vec![
                "workflow",
                "resume",
                "run_x",
                "--if-unfinished",
                "--mode",
                "bypass"
            ],
        );
    }

    // ── ISSUES.md I-82: the resume worker's approver round-trip ──

    #[test]
    fn build_resume_argv_includes_approver_only_for_approve_when_present() {
        // The bug: `request_resume_approval` learned the web approver but
        // never persisted it anywhere the resume worker could read, so the
        // spawned `workflow approve` always re-derived `whoami::username()`
        // — the identity of whatever account runs `cp serve`, not the real
        // web-initiated actor. `--approver` must be present whenever the
        // marker carried one AND the subcommand is `approve`.
        assert_eq!(
            build_resume_argv("approve", "run_x", None, None, Some("web")),
            vec!["workflow", "approve", "run_x", "--approver", "web"],
        );
        // No approver on the marker (e.g. a record written before this
        // field existed) — `--approver` omitted, falls back to
        // `whoami::username()` exactly like before this field existed.
        assert_eq!(
            build_resume_argv("approve", "run_x", None, None, None),
            vec!["workflow", "approve", "run_x"],
        );
        // Composes with `--gate` and `--mode`.
        assert_eq!(
            build_resume_argv(
                "approve",
                "run_x",
                Some("gate_b"),
                Some("bypass"),
                Some("web"),
            ),
            vec![
                "workflow",
                "approve",
                "run_x",
                "--gate",
                "gate_b",
                "--approver",
                "web",
                "--mode",
                "bypass",
            ],
        );
        // `workflow resume` (a cooperative-pause resume) has no
        // approver/gate-decision concept — `--approver` must never appear
        // even if `approver` is `Some` (e.g. a stale marker field left
        // over from a different flow).
        assert_eq!(
            build_resume_argv("resume", "run_x", None, None, Some("web")),
            vec!["workflow", "resume", "run_x", "--if-unfinished"],
        );
    }

    /// How long a spawned fake `rupu` gets to run and leave its output
    /// behind. Generous on purpose: the child is a detached `/bin/sh` the
    /// test never waits for, and a loaded CI runner can take seconds to
    /// schedule it. The polls return as soon as the output is there.
    const SPAWNED_SCRIPT_BUDGET: Duration = Duration::from_secs(10);

    /// Poll for the capture script's argv output and return it.
    ///
    /// Waits for a NON-EMPTY read, which is the whole point: the script is
    /// `echo "$@" >> file`, and the shell's `>>` redirect creates the file
    /// *before* `echo` writes into it. Breaking on the first successful
    /// `read_to_string` therefore has a real window in which it returns
    /// `Ok("")` — the child has started but not yet written. On a loaded
    /// runner that window is wide enough to hit, and an empty capture
    /// silently satisfies any `!captured.contains(..)` assertion, so this
    /// was both a flake and a false-negative.
    async fn poll_captured_argv(capture_path: &std::path::Path) -> String {
        let deadline = std::time::Instant::now() + SPAWNED_SCRIPT_BUDGET;
        while std::time::Instant::now() < deadline {
            if let Ok(s) = std::fs::read_to_string(capture_path) {
                if !s.trim().is_empty() {
                    return s;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "capture script should have run and recorded its argv within {SPAWNED_SCRIPT_BUDGET:?} \
             (at {})",
            capture_path.display()
        );
    }

    /// [`exec_ready_script`] that appends its argv to `capture_path`.
    fn capture_script(
        script_path: &std::path::Path,
        capture_path: &std::path::Path,
    ) -> std::path::PathBuf {
        exec_ready_script(
            script_path,
            &format!("echo \"$@\" >> {}\n", capture_path.display()),
        )
    }

    /// A 2-gate `AwaitingApproval` run for the resume-worker round-trip
    /// tests — both `gate_a` and `gate_b` genuinely parked.
    fn multi_gate_resume_record(id: &str) -> rupu_orchestrator::RunRecord {
        use rupu_orchestrator::runs::AwaitingGate;
        let now = chrono::Utc::now();
        let mut rec = rupu_orchestrator::RunRecord {
            customer: None,
            id: id.into(),
            workflow_name: "g".into(),
            status: RunStatus::AwaitingApproval,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: std::path::PathBuf::from("/tmp/proj"),
            transcript_dir: std::path::PathBuf::from("/tmp/proj/.rupu/transcripts"),
            started_at: now,
            finished_at: None,
            final_output: None,
            error_message: None,
            awaiting: vec![
                AwaitingGate {
                    step_id: "gate_a".into(),
                    prompt: Some("approve a?".into()),
                    since: now,
                    expires_at: None,
                },
                AwaitingGate {
                    step_id: "gate_b".into(),
                    prompt: Some("approve b?".into()),
                    since: now,
                    expires_at: None,
                },
            ],
            awaiting_step_id: None,
            approval_prompt: None,
            awaiting_since: None,
            expires_at: None,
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
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        };
        rec.sync_awaiting_compat();
        rec
    }

    /// The full round-trip this bug slipped through on: a web operator
    /// approved gate_b of a 2-gate run on a binary that recorded the
    /// approve on the marker alone (`resume_gate_id`, no decision — spec
    /// §7 records the decision itself since), so the resume worker spawns
    /// `workflow approve` for it; `resume_one_run` (the worker's per-run
    /// body) reads that marker and spawns the child with `--gate gate_b` in
    /// its REAL argv — verified by pointing the spawn at a capture script
    /// instead of a real `rupu` binary, so this asserts on the literal argv
    /// a production spawn would receive, not just on marker-field
    /// plumbing. Must FAIL on the pre-fix code (which had no
    /// `resume_gate_id` field/argv wiring at all — verified via a temporary
    /// revert, see the T5b-2b-i report) and PASS with the fix.
    #[tokio::test]
    async fn resume_one_run_passes_the_markers_gate_id_to_the_spawned_approve_child() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let mut rec = multi_gate_resume_record("run_resume_worker_gate_b");
        legacy_web_marker(&mut rec, Some("gate_b"));
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval: {}\n  - id: gate_b\n    approval: {}\n",
            )
            .unwrap();

        // A capture script standing in for the real `rupu` binary: appends
        // its argv to a file instead of actually running anything.
        let capture_path = tmp.path().join("captured_argv.txt");
        let script_path = capture_script(&tmp.path().join("capture.sh"), &capture_path);

        resume_one_run(Arc::clone(&store), rec.id.clone(), Some(script_path)).await;

        // The script runs asynchronously (detached, not awaited by
        // `resume_one_run` itself) — poll briefly for its output. gate_b,
        // not gate_a, is the target; and (ISSUES.md I-82) the web
        // approve's true actor, "web", reaches the spawned child so it
        // lands on the gate decision row, instead of the child silently
        // re-deriving `whoami::username()`.
        let captured = poll_captured_argv(&capture_path).await;
        assert_eq!(
            captured.trim(),
            format!("workflow approve {} --gate gate_b --approver web", rec.id)
        );

        // The marker was cleared (spawn succeeded) — the child now owns
        // resolving gate_b for real.
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_requested_at.is_none());
        assert!(reloaded.resume_gate_id.is_none());
        assert!(reloaded.resume_approver.is_none());
    }

    /// Single-gate parity: a legacy/sole-gate marker (`resume_gate_id:
    /// None`, no decision recorded) must still spawn a working `workflow
    /// approve` — `--gate` omitted, exactly like before this field existed.
    #[tokio::test]
    async fn resume_one_run_omits_gate_for_a_sole_gate_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let mut rec = multi_gate_resume_record("run_resume_worker_sole");
        // Collapse to a single parked gate.
        rec.awaiting.truncate(1);
        rec.sync_awaiting_compat();
        legacy_web_marker(&mut rec, None);
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval: {}\n",
            )
            .unwrap();

        let capture_path = tmp.path().join("captured_argv.txt");
        let script_path = capture_script(&tmp.path().join("capture.sh"), &capture_path);

        resume_one_run(Arc::clone(&store), rec.id.clone(), Some(script_path)).await;

        let captured = poll_captured_argv(&capture_path).await;
        assert_eq!(
            captured.trim(),
            format!("workflow approve {} --approver web", rec.id),
            "a sole-gate approve passes no --gate"
        );
    }

    /// A web approve as a binary from before spec §7 recorded it: on the
    /// run's marker alone (naming `gate`, or none for a sole gate), with no
    /// decision — the resume worker spawns `workflow approve` for it.
    fn legacy_web_marker(rec: &mut rupu_orchestrator::RunRecord, gate: Option<&str>) {
        rec.resume_requested_at = Some(chrono::Utc::now());
        rec.resume_gate_id = gate.map(str::to_string);
        rec.resume_approver = Some("web".into());
    }

    /// Wait for `pid` to stop being reported as running, within the
    /// spawned-script budget; `true` when it did.
    async fn poll_pid_gone(pid: u32) -> bool {
        let deadline = std::time::Instant::now() + SPAWNED_SCRIPT_BUDGET;
        while std::time::Instant::now() < deadline {
            if !rupu_orchestrator::runs::pid_is_running(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// A child the resume worker spawned is reaped once it exits: its pid
    /// is no longer reported running. Before, every child `cp serve`
    /// spawned was dropped without a wait, so each one stayed a zombie —
    /// one per spawn against the per-user process limit — and a crashed
    /// runner's pid still read as alive to the orphan reaper and to the
    /// stranded-decision check.
    #[tokio::test]
    async fn the_resume_worker_reaps_the_child_it_spawned() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let mut rec = multi_gate_resume_record("run_resume_worker_reaps");
        rec.awaiting.truncate(1);
        rec.sync_awaiting_compat();
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval: {}\n",
            )
            .unwrap();
        store
            .request_resume_approval(&rec.id, "web", None, chrono::Utc::now(), None)
            .unwrap();
        // The fake `rupu` records its own pid and exits at once.
        let pid_path = tmp.path().join("child.pid");
        let exe = exec_ready_script(
            &tmp.path().join("pid.sh"),
            &format!("echo $$ > {}\n", pid_path.display()),
        );

        resume_one_run(Arc::clone(&store), rec.id.clone(), Some(exe)).await;

        let pid: u32 = poll_captured_argv(&pid_path)
            .await
            .trim()
            .parse()
            .expect("the child wrote its pid");
        assert!(
            poll_pid_gone(pid).await,
            "the exited child {pid} is still reported running: it was never reaped"
        );
    }

    /// The resume worker spawns nothing for a marker that is gone by the
    /// time it reloads the run — consumed by another spawner between the
    /// listing and the claim — and only gives its claim back.
    #[tokio::test]
    async fn the_resume_worker_spawns_nothing_when_the_marker_is_gone_on_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let rec = multi_gate_resume_record("run_resume_worker_marker_gone");
        store
            .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
            .unwrap();
        let now = chrono::Utc::now();
        store
            .request_resume_approval(&rec.id, "web", None, now, Some("gate_a"))
            .unwrap();
        let listed = store.list_pending_resume(now).unwrap();
        assert_eq!(listed.len(), 1, "listed with its marker");
        // Claimed by another spawner, which consumes the marker and gives
        // the claim back — then the worker claims the run it listed.
        assert!(store.claim_resume(&rec.id, "other-spawner", now).unwrap());
        assert_eq!(
            store
                .clear_resume_if_marked_at(&rec.id, listed[0].resume_requested_at)
                .unwrap(),
            rupu_orchestrator::runs::ResumeGiveBack::Cleared
        );
        assert!(store.claim_resume(&rec.id, "resume-worker", now).unwrap());
        let (exe, capture_path) = capture_exe(tmp.path());

        let log = logs_of(resume_one_run(
            Arc::clone(&store),
            rec.id.clone(),
            Some(exe),
        ))
        .await;

        assert!(
            log.contains("the marker it listed is gone, consumed since; nothing to spawn")
                && !log.contains("spawned workflow subprocess"),
            "it decided to spawn nothing: {log}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !capture_path.exists(),
            "no child for a marker that is gone: {:?}",
            std::fs::read_to_string(&capture_path)
        );
        let after = store.load(&rec.id).unwrap();
        assert_eq!(after.resume_claimed_at, None, "the claim is given back");
        assert_eq!(after.resume_requested_at, None);
    }

    /// The subcommand comes from the run as it is at the reload, not from
    /// the listing: a marker an older binary set without a decision lists
    /// as a `workflow approve`, but a decision recorded on the run by the
    /// time the worker reloads it — which `approve` would refuse as already
    /// decided — makes it a `workflow resume`, which applies every one.
    #[tokio::test]
    async fn the_resume_worker_picks_its_subcommand_from_the_reloaded_run() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let now = chrono::Utc::now();
        let mut rec = multi_gate_resume_record("run_resume_worker_reloaded_subcommand");
        legacy_web_marker(&mut rec, Some("gate_a"));
        store
            .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
            .unwrap();
        let listed = store.list_pending_resume(now).unwrap();
        assert_eq!(resume_subcommand(&listed[0]), "approve", "as listed");
        assert!(store.claim_resume(&rec.id, "resume-worker", now).unwrap());
        // By the reload, gate_a's approval has been recorded on the run.
        store
            .approve_gate(&rec.id, "operator", now, Some("gate_a"))
            .unwrap();
        let (exe, capture_path) = capture_exe(tmp.path());

        resume_one_run(Arc::clone(&store), rec.id.clone(), Some(exe)).await;

        let captured = poll_captured_argv(&capture_path).await;
        assert_eq!(
            captured.trim(),
            format!("workflow resume {} --if-unfinished", rec.id),
            "the child applies the recorded decision instead of re-deciding the gate"
        );
    }

    /// A `MakeWriter` that keeps what a test's subscriber writes.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// `fut`, run with this thread's log output captured: what it logged.
    async fn logs_of<T>(fut: impl std::future::Future<Output = T>) -> String {
        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        fut.await;
        drop(guard);
        let text = log.0.lock().unwrap().clone();
        String::from_utf8(text).unwrap()
    }

    /// What a spawner's give-back logs is what it did to the run's marker:
    /// cleared while it is the one the spawner read; kept, with only the
    /// claim released, when the spawner took no marker as its own or the
    /// one it read was replaced since; and nothing at all on a cancelled
    /// run. Before, every kept marker was logged as "written since the
    /// look" — false for a spawner that read none — and a cancelled run as
    /// a released claim.
    #[tokio::test]
    async fn give_back_resume_logs_exactly_what_it_did_to_the_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let store = rupu_orchestrator::RunStore::new(tmp.path().join("runs"));
        let now = chrono::Utc::now();
        let earlier = now - chrono::Duration::seconds(5);
        let claimed_with_marker = |id: &str, status: RunStatus| {
            let mut rec = multi_gate_resume_record(id);
            rec.status = status;
            rec.resume_requested_at = Some(now);
            rec.resume_claimed_at = Some(now);
            rec.resume_claimed_by = Some("spawner".into());
            store
                .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
                .unwrap();
            rec.id
        };
        let cleared = claimed_with_marker("run_give_back_cleared", RunStatus::AwaitingApproval);
        let none_read = claimed_with_marker("run_give_back_none_read", RunStatus::AwaitingApproval);
        let replaced = claimed_with_marker("run_give_back_replaced", RunStatus::AwaitingApproval);
        let cancelled = claimed_with_marker("run_give_back_cancelled", RunStatus::Cancelled);

        for (id, read, logged) in [
            (
                &cleared,
                Some(now),
                "spawner: cleared the resume marker it read and released its claim",
            ),
            (
                &none_read,
                None,
                "spawner: released its claim; it took no marker as its own, so any marker on the run stays for the resume worker",
            ),
            (
                &replaced,
                Some(earlier),
                "spawner: released its claim; the marker it read was replaced or consumed since, so any marker on the run now stays for the resume worker",
            ),
            (
                &cancelled,
                Some(now),
                "spawner: the run is cancelled; its resume marker and claim are left as they are",
            ),
        ] {
            let log = logs_of(give_back_resume(&store, id, read, "spawner")).await;
            assert!(log.contains(logged), "{id}: {log}");
        }

        let after = |id: &str| {
            let rec = store.load(id).unwrap();
            (rec.resume_requested_at, rec.resume_claimed_at)
        };
        assert_eq!(after(&cleared), (None, None));
        assert_eq!(after(&none_read), (Some(now), None));
        assert_eq!(after(&replaced), (Some(now), None));
        assert_eq!(after(&cancelled), (Some(now), Some(now)));
    }

    /// gate_a: `timeout_seconds: 10`, `on_timeout: reject`, no `on_reject:`
    /// (an empty chain). gate_b: a plain gate with NO timeout — must never be
    /// touched by timing out gate_a.
    ///
    /// NOTE (I-36): this fixture used to rely on `cheap_on_reject_chain_len`
    /// short-circuiting an empty chain before the heavy
    /// `build_reject_cleanup_opts`/`run_reject_cleanup` path, which needs real
    /// config/resolver/MCP-registry wiring this unit test avoids. That
    /// short-circuit was REMOVED — skipping the chain also skipped the only
    /// `emit_gate_result` call, so an empty-chain reject recorded no gate
    /// decision. The empty chain here is now purely about keeping this test
    /// focused on sibling-gate isolation.
    const GATE_A_REJECT_GATE_B_NONE_YAML: &str =
        "name: g\nsteps:\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: reject\n  - id: gate_b\n    approval: {}\n";

    /// Task 5b-2a: the sweep must time out ONLY the overdue gate in a
    /// multi-gate `awaiting` set, leaving every other parked gate — and the
    /// run's `AwaitingApproval` status — untouched.
    #[tokio::test]
    async fn run_gate_sweep_times_out_only_the_overdue_gate_leaves_sibling_parked() {
        // The reject cleanup's opts rebuild builds SCM connectors: TLS
        // client construction needs the process-level crypto provider
        // `main` installs.
        crate::test_support::ensure_crypto_provider();
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        // Never actually spawned in this scenario: the only overdue gate
        // routes to `on_timeout: reject` with a 0-length `on_reject` chain,
        // which never reaches the `ExpireApprove` spawn branch.
        let exe = std::env::current_exe().unwrap();

        let now = chrono::Utc::now();
        let since = now - chrono::Duration::seconds(120);
        let mut rec = rupu_orchestrator::RunRecord {
            customer: None,
            id: "run_sweep_multi_gate".into(),
            workflow_name: "g".into(),
            status: RunStatus::AwaitingApproval,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: tmp.path().to_path_buf(),
            transcript_dir: tmp.path().to_path_buf(),
            started_at: since,
            finished_at: None,
            final_output: None,
            error_message: None,
            awaiting: vec![
                rupu_orchestrator::runs::AwaitingGate {
                    step_id: "gate_a".into(),
                    prompt: Some("approve a?".into()),
                    since,
                    expires_at: Some(now - chrono::Duration::seconds(30)), // overdue
                },
                rupu_orchestrator::runs::AwaitingGate {
                    step_id: "gate_b".into(),
                    prompt: Some("approve b?".into()),
                    since,
                    expires_at: None, // no timeout — must never expire
                },
            ],
            awaiting_step_id: None,
            approval_prompt: None,
            awaiting_since: None,
            expires_at: None,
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
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        };
        rec.sync_awaiting_compat();
        store
            .create(rec.clone(), GATE_A_REJECT_GATE_B_NONE_YAML)
            .unwrap();

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(
            reloaded.status,
            RunStatus::AwaitingApproval,
            "gate_b is still parked — the run must not finalize"
        );
        assert_eq!(reloaded.awaiting.len(), 1);
        assert_eq!(reloaded.awaiting[0].step_id, "gate_b");
        assert_eq!(reloaded.awaiting_step_id.as_deref(), Some("gate_b"));
    }

    /// gate_a: `on_timeout: approve`. gate_b: `on_timeout: reject` with no
    /// `on_reject:` (empty chain, same short-circuit as
    /// `GATE_A_REJECT_GATE_B_NONE_YAML`).
    const GATE_A_APPROVE_GATE_B_REJECT_YAML: &str = "name: g\nsteps:\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: approve\n  - id: gate_b\n    approval:\n      timeout_seconds: 10\n      on_timeout: reject\n";

    /// A SINGLE sweep pass over two concurrently-overdue gates with mixed
    /// `on_timeout` policies — gate_a: `approve` (processed first, per
    /// `awaiting`'s order), gate_b: `reject` (processed second). The approve
    /// branch claims the resume and hands gate_a off to a detached
    /// `workflow approve --gate gate_a` child, which removes gate_a under
    /// the run lock when it runs; gate_b's own expiry re-reads the record
    /// under the same lock and rejects only gate_b (a path-scoped decision:
    /// the run turns `Rejected` only once the set is empty). So after the
    /// pass the run is still `AwaitingApproval` with exactly gate_a parked
    /// — handed off, not resurrected and not dropped — and the child's
    /// approve then completes from that persisted state. (Before the
    /// writers took the lock, the sweep dropped gate_a from its own
    /// in-memory copy so a later stale whole-record write would not clobber
    /// the child; that copy's write made the run `Rejected` with gate_a's
    /// approve policy never applied.)
    #[tokio::test]
    async fn run_gate_sweep_two_overdue_mixed_policy_gates_rejects_only_gate_b_and_leaves_the_handed_off_gate_parked(
    ) {
        // The reject cleanup's opts rebuild builds SCM connectors: TLS
        // client construction needs the process-level crypto provider
        // `main` installs.
        crate::test_support::ensure_crypto_provider();
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        // A trivial, instantly-exiting binary — the sweep's `ExpireApprove`
        // branch really does spawn it (so the fix's "on a *successful*
        // spawn" in-memory removal actually exercises), but it ignores
        // every arg and never touches `run.json`, so it can't itself
        // resolve the race this test is isolating.
        let exe = std::path::PathBuf::from("true");

        let now = chrono::Utc::now();
        let since = now - chrono::Duration::seconds(120);
        let mut rec = rupu_orchestrator::RunRecord {
            customer: None,
            id: "run_sweep_mixed_policy".into(),
            workflow_name: "g".into(),
            status: RunStatus::AwaitingApproval,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: tmp.path().to_path_buf(),
            transcript_dir: tmp.path().to_path_buf(),
            started_at: since,
            finished_at: None,
            final_output: None,
            error_message: None,
            awaiting: vec![
                rupu_orchestrator::runs::AwaitingGate {
                    step_id: "gate_a".into(),
                    prompt: Some("approve a?".into()),
                    since,
                    expires_at: Some(now - chrono::Duration::seconds(30)), // overdue
                },
                rupu_orchestrator::runs::AwaitingGate {
                    step_id: "gate_b".into(),
                    prompt: Some("approve b?".into()),
                    since,
                    expires_at: Some(now - chrono::Duration::seconds(30)), // overdue
                },
            ],
            awaiting_step_id: None,
            approval_prompt: None,
            awaiting_since: None,
            expires_at: None,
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
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        };
        rec.sync_awaiting_compat();
        store
            .create(rec.clone(), GATE_A_APPROVE_GATE_B_REJECT_YAML)
            .unwrap();

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(
            reloaded.status,
            RunStatus::AwaitingApproval,
            "gate_b's reject is path-scoped; gate_a is still parked for the child"
        );
        let parked: Vec<&str> = reloaded
            .awaiting
            .iter()
            .map(|g| g.step_id.as_str())
            .collect();
        assert_eq!(
            parked,
            ["gate_a"],
            "gate_b rejected, gate_a handed off: {reloaded:?}"
        );
        assert_eq!(
            reloaded.resume_claimed_by, None,
            "the claim was released once the child was spawned (the worker's protocol)"
        );
        // The detached child's own approve completes from that state.
        let decision = store
            .approve_gate(&rec.id, "sweep", chrono::Utc::now(), Some("gate_a"))
            .expect("gate_a is still there to approve");
        assert!(matches!(
            decision,
            rupu_orchestrator::ApprovalDecision::Approved { ref step_id, .. } if step_id == "gate_a"
        ));
        let resumed = store.load(&rec.id).unwrap();
        assert_eq!(resumed.status, RunStatus::Running);
        assert!(resumed.awaiting.is_empty());
    }

    /// An `AwaitingApproval` run with `gates` parked in that order, each
    /// overdue by 30s, its workspace at `workspace`.
    fn overdue_gates_record(
        id: &str,
        workspace: &std::path::Path,
        gates: &[&str],
    ) -> rupu_orchestrator::RunRecord {
        let now = chrono::Utc::now();
        let since = now - chrono::Duration::seconds(120);
        let mut rec = multi_gate_resume_record(id);
        rec.workspace_path = workspace.to_path_buf();
        rec.transcript_dir = workspace.to_path_buf();
        rec.started_at = since;
        rec.awaiting = gates
            .iter()
            .map(|g| rupu_orchestrator::runs::AwaitingGate {
                step_id: g.to_string(),
                prompt: Some(format!("approve {g}?")),
                since,
                expires_at: Some(now - chrono::Duration::seconds(30)),
            })
            .collect();
        rec.sync_awaiting_compat();
        rec
    }

    /// The gates still parked on `rec`, in order.
    fn parked(rec: &rupu_orchestrator::RunRecord) -> Vec<String> {
        rec.awaiting.iter().map(|g| g.step_id.clone()).collect()
    }

    /// The fake `rupu` for the hand-off tests: records its argv and copies
    /// the run's `step_results.jsonl` as it is the instant it starts (an
    /// empty copy when the file does not exist yet) — what the detached
    /// `workflow approve` child reads before it resumes the run. Returns
    /// the script and the (argv capture, copy) paths; the copy appears
    /// atomically (written to a temp name, then moved).
    fn handoff_script(
        dir: &std::path::Path,
        runs_root: &std::path::Path,
        run_id: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let argv_path = dir.join(format!("{run_id}.argv.txt"));
        let copy_path = dir.join(format!("{run_id}.step_results.copy"));
        let src = runs_root.join(run_id).join("step_results.jsonl");
        let body = format!(
            "echo \"$@\" >> {argv}\nif [ -f {src} ]; then cp {src} {copy}.tmp; else : > {copy}.tmp; fi\nmv {copy}.tmp {copy}\n",
            argv = argv_path.display(),
            src = src.display(),
            copy = copy_path.display(),
        );
        let script = exec_ready_script(&dir.join(format!("{run_id}.sh")), &body);
        (script, argv_path, copy_path)
    }

    /// Wait for `path` to appear and return its contents.
    async fn poll_file(path: &std::path::Path) -> String {
        let deadline = std::time::Instant::now() + SPAWNED_SCRIPT_BUDGET;
        while std::time::Instant::now() < deadline {
            if let Ok(s) = std::fs::read_to_string(path) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "{} never appeared within {SPAWNED_SCRIPT_BUDGET:?}",
            path.display()
        );
    }

    /// Whether a `step_results.jsonl` snapshot holds gate_b's `rejected`
    /// gate result.
    fn holds_gate_b_rejected(step_results_jsonl: &str) -> bool {
        step_results_jsonl
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .any(|row| {
                row["step_id"] == "gate_b"
                    && row["output"]
                        .as_str()
                        .and_then(|o| serde_json::from_str::<serde_json::Value>(o).ok())
                        .is_some_and(|o| o["decision"] == "rejected")
            })
    }

    /// Within one pass over `[gate_a: approve, gate_b: reject]`, gate_a's
    /// hand-off (a detached `workflow approve --gate gate_a`) used to be
    /// spawned before gate_b's reject and its `on_reject` cleanup ran — and
    /// gate_b's `rejected` step result is written only by that cleanup.
    /// The child reads `step_results.jsonl` as it starts; without that
    /// record the resumed DAG has no result for gate_b and re-parks it
    /// with a fresh timeout, so the cleanup chain runs again on the next
    /// timeout and the run ends `Rejected`. The hand-off must start only
    /// once the run's whole gate loop, every reject's cleanup included,
    /// is done: the fake child's snapshot of `step_results.jsonl` already
    /// holds gate_b's `rejected` record.
    #[tokio::test]
    async fn run_gate_sweep_hands_off_an_approve_only_after_the_sibling_reject_s_cleanup_wrote_its_result(
    ) {
        // The reject cleanup's opts rebuild builds SCM connectors: TLS
        // client construction needs the process-level crypto provider
        // `main` installs.
        crate::test_support::ensure_crypto_provider();
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().to_path_buf();
        let store = Arc::new(rupu_orchestrator::RunStore::new(global.join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: global.join("hosts"),
        };
        let rec =
            overdue_gates_record("run_sweep_handoff_order", tmp.path(), &["gate_a", "gate_b"]);
        store
            .create(rec.clone(), GATE_A_APPROVE_GATE_B_REJECT_YAML)
            .unwrap();
        let (exe, argv_path, copy_path) = handoff_script(tmp.path(), &store.root, &rec.id);

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            global,
        )
        .await;

        let seen_by_child = poll_file(&copy_path).await;
        assert!(
            holds_gate_b_rejected(&seen_by_child),
            "the child was spawned before gate_b's rejected result was written; it saw: \
             {seen_by_child:?}"
        );
        let argv = poll_captured_argv(&argv_path).await;
        assert!(
            argv.contains("workflow approve run_sweep_handoff_order --gate gate_a"),
            "the hand-off targets gate_a: {argv:?}"
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(parked(&reloaded), ["gate_a"]);
        assert_eq!(
            reloaded.resume_claimed_by, None,
            "the claim was released once the child was spawned"
        );
    }

    /// `[approve, reject]` ends exactly like `[reject, approve]`: the run
    /// still `AwaitingApproval` with the approve gate parked for its
    /// detached child, the claim released, gate_b's `rejected` result
    /// recorded once and already on disk when the child starts, and the
    /// child spawned for gate_a.
    #[tokio::test]
    async fn run_gate_sweep_mixed_policy_gates_end_the_same_in_either_order() {
        // The reject cleanup's opts rebuild builds SCM connectors: TLS
        // client construction needs the process-level crypto provider
        // `main` installs.
        crate::test_support::ensure_crypto_provider();
        let mut outcomes = Vec::new();
        for (id, order) in [
            ("run_sweep_order_ab", ["gate_a", "gate_b"]),
            ("run_sweep_order_ba", ["gate_b", "gate_a"]),
        ] {
            // A store of its own per order: the sweep walks every run in
            // the store, and the first run's approve gate stays parked
            // (its fake child approves nothing).
            let tmp = tempfile::tempdir().unwrap();
            let global = tmp.path().to_path_buf();
            let store = Arc::new(rupu_orchestrator::RunStore::new(global.join("runs")));
            let hosts = rupu_workspace::HostStore {
                root: global.join("hosts"),
            };
            let rec = overdue_gates_record(id, tmp.path(), &order);
            store
                .create(rec.clone(), GATE_A_APPROVE_GATE_B_REJECT_YAML)
                .unwrap();
            let (exe, argv_path, copy_path) = handoff_script(tmp.path(), &store.root, id);
            run_gate_sweep(
                Arc::clone(&store),
                hosts,
                exe,
                "sweep-test".to_string(),
                global,
            )
            .await;
            let seen_by_child = poll_file(&copy_path).await;
            let argv = poll_captured_argv(&argv_path)
                .await
                .trim()
                .replace(id, "<run>");
            let reloaded = store.load(id).unwrap();
            let results: Vec<(String, bool)> = store
                .read_step_results(id)
                .unwrap()
                .iter()
                .map(|r| (r.step_id.clone(), r.output.contains("\"rejected\"")))
                .collect();
            outcomes.push((
                reloaded.status,
                parked(&reloaded),
                reloaded.resume_claimed_by.clone(),
                results,
                holds_gate_b_rejected(&seen_by_child),
                argv,
            ));
        }
        assert_eq!(outcomes[0], outcomes[1], "the gate order must not matter");
        let (status, parked_gates, claimed_by, results, child_saw_reject, argv) = &outcomes[0];
        assert_eq!(*status, RunStatus::AwaitingApproval);
        assert_eq!(parked_gates, &["gate_a"]);
        assert_eq!(*claimed_by, None);
        assert_eq!(results, &[("gate_b".to_string(), true)]);
        assert!(child_saw_reject);
        assert_eq!(argv, "workflow approve <run> --gate gate_a");
    }

    /// A hand-off is re-checked against fresh state before it claims or
    /// spawns: a gate approved meanwhile (here through a web marker the
    /// resume worker consumed, i.e. `approve_gate`) is no longer parked,
    /// so the hand-off is skipped — no claim, no child, and a newer marker
    /// on the record (a web approve of the sibling the resume worker has
    /// not picked up yet) is left intact rather than wiped by the
    /// post-spawn `clear_resume`. The same when the run is no longer
    /// `AwaitingApproval` at all.
    #[tokio::test]
    async fn a_hand_off_is_skipped_once_its_gate_was_approved_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let now = chrono::Utc::now();

        // gate_a approved meanwhile, gate_b still parked with a fresh web
        // marker of its own.
        let rec = multi_gate_resume_record("run_handoff_gate_gone");
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval: {}\n  - id: gate_b\n    approval: {}\n",
            )
            .unwrap();
        store
            .approve_gate(&rec.id, "web", now, Some("gate_a"))
            .unwrap();
        store
            .request_resume_approval(&rec.id, "web", None, now, Some("gate_b"))
            .unwrap();
        let (exe, argv_path, _copy) = handoff_script(tmp.path(), &store.root, &rec.id);
        assert!(
            !hand_off_timed_out_approve(&store, &exe, "sweep-test", &rec.id, "gate_a", now).await,
            "nothing handed off"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !argv_path.exists(),
            "no child was spawned for a gate that is no longer parked"
        );
        let reloaded = store.load(&rec.id).unwrap();
        // Both approvals are recorded (spec §7: a web approve records its
        // decision), so no gate is parked and the run waits for its runner.
        assert_eq!(reloaded.status, RunStatus::Running);
        assert!(parked(&reloaded).is_empty());
        assert_eq!(reloaded.gate_decisions.len(), 2);
        assert_eq!(reloaded.resume_claimed_at, None, "nothing was claimed");
        assert!(
            reloaded.resume_requested_at.is_some(),
            "gate_b's web marker survives"
        );
        assert_eq!(reloaded.resume_gate_id.as_deref(), Some("gate_b"));
        assert_eq!(reloaded.resume_approver.as_deref(), Some("web"));

        // The run no longer awaiting at all (both gates approved): skipped
        // the same way.
        let rec = multi_gate_resume_record("run_handoff_run_running");
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval: {}\n  - id: gate_b\n    approval: {}\n",
            )
            .unwrap();
        store
            .approve_gate(&rec.id, "web", now, Some("gate_a"))
            .unwrap();
        store
            .approve_gate(&rec.id, "web", now, Some("gate_b"))
            .unwrap();
        assert_eq!(store.load(&rec.id).unwrap().status, RunStatus::Running);
        let (exe, argv_path, _copy) = handoff_script(tmp.path(), &store.root, &rec.id);
        assert!(
            !hand_off_timed_out_approve(&store, &exe, "sweep-test", &rec.id, "gate_a", now).await,
            "nothing handed off"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!argv_path.exists(), "no child for a run that is Running");
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
        assert_eq!(reloaded.resume_claimed_at, None);
    }

    /// The fresh `outcome` decides the hand-off, not the stale listing. The
    /// test takes the run lock first, starts the sweep (which lists gate_a
    /// as overdue and then waits for the lock at its expiry), approves
    /// gate_a under the lock as the web path's resume worker would and
    /// records a web approve of gate_b on the way, then releases: the
    /// sweep's re-decision finds no gate to expire (`None`) and must neither
    /// claim, spawn, nor clear — gate_b's marker survives for the resume
    /// worker. Before, `ExpireApprove` ignored the fresh outcome and the
    /// post-spawn `clear_resume` wiped that marker, so gate_b's approve was
    /// lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_gate_sweep_does_not_hand_off_a_gate_approved_since_it_listed_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().to_path_buf();
        let store = Arc::new(rupu_orchestrator::RunStore::new(global.join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: global.join("hosts"),
        };
        let now = chrono::Utc::now();
        let mut rec = overdue_gates_record("run_sweep_stale_listing", tmp.path(), &["gate_a"]);
        rec.awaiting.push(rupu_orchestrator::runs::AwaitingGate {
            step_id: "gate_b".into(),
            prompt: Some("approve b?".into()),
            since: rec.started_at,
            expires_at: None,
        });
        rec.sync_awaiting_compat();
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: approve\n  - id: gate_b\n    approval: {}\n",
            )
            .unwrap();
        let (exe, argv_path, _copy) = handoff_script(tmp.path(), &store.root, &rec.id);

        // Another process holds the run lock, approves gate_a and records
        // gate_b's web marker under it, then releases after 300ms.
        let lock_path = store.root.join(&rec.id).join("run.json.lock");
        let other = rupu_orchestrator::RunStore::new(store.root.clone());
        let run_id = rec.id.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .unwrap();
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let mut current = other.load(&run_id).unwrap();
            current.awaiting.retain(|g| g.step_id != "gate_a");
            current.sync_awaiting_compat();
            current.resume_requested_at = Some(now);
            current.resume_gate_id = Some("gate_b".into());
            current.resume_approver = Some("web".into());
            other.update(&current).unwrap();
            drop(file);
        });
        locked_rx.recv().unwrap();

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            global,
        )
        .await;
        holder.join().unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !argv_path.exists(),
            "no child was spawned for the gate approved since the listing"
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(parked(&reloaded), ["gate_b"]);
        assert_eq!(reloaded.resume_claimed_at, None, "nothing was claimed");
        assert_eq!(
            reloaded.resume_requested_at,
            Some(now),
            "gate_b's web marker survives for the resume worker"
        );
        assert_eq!(reloaded.resume_gate_id.as_deref(), Some("gate_b"));
        assert_eq!(reloaded.resume_approver.as_deref(), Some("web"));
    }

    /// A web approve of a SIBLING gate, recorded (`request_resume_approval`,
    /// as `POST /api/runs/:id/approve?gate=gate_b` does — the CP has
    /// answered 200) but not yet consumed by the resume worker (it polls
    /// every 4s), must survive a timed-out sibling's hand-off: gate_a's
    /// child carries neither gate_b's mode nor its approver, and after the
    /// sweep gate_b's marker is intact with the sweep's claim released, so
    /// the resume worker still claims it and spawns gate_b's approve with
    /// its gate, approver and mode. Before, the hand-off cleared the whole
    /// marker after its spawn and passed gate_b's mode to gate_a's child.
    #[tokio::test]
    async fn a_hand_off_leaves_a_sibling_gate_s_web_marker_for_the_resume_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().to_path_buf();
        let store = Arc::new(rupu_orchestrator::RunStore::new(global.join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: global.join("hosts"),
        };
        let mut rec = overdue_gates_record("run_sweep_sibling_marker", tmp.path(), &["gate_a"]);
        rec.awaiting.push(rupu_orchestrator::runs::AwaitingGate {
            step_id: "gate_b".into(),
            prompt: Some("approve b?".into()),
            since: rec.started_at,
            expires_at: None,
        });
        rec.sync_awaiting_compat();
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: approve\n  - id: gate_b\n    approval: {}\n",
            )
            .unwrap();
        store
            .request_resume_approval(
                &rec.id,
                "web",
                Some("bypass"),
                chrono::Utc::now(),
                Some("gate_b"),
            )
            .expect("the web approve of gate_b is recorded");
        let (exe, argv_path, _copy) = handoff_script(tmp.path(), &store.root, &rec.id);

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            global,
        )
        .await;

        let argv = poll_captured_argv(&argv_path).await;
        assert_eq!(
            argv.trim(),
            format!("workflow approve {} --gate gate_a", rec.id),
            "gate_a's child carries neither gate_b's mode nor its approver"
        );
        let after = store.load(&rec.id).unwrap();
        assert!(
            after.resume_requested_at.is_some(),
            "gate_b's web approve is still pending"
        );
        assert_eq!(after.resume_gate_id.as_deref(), Some("gate_b"));
        assert_eq!(after.resume_approver.as_deref(), Some("web"));
        assert_eq!(after.resume_mode.as_deref(), Some("bypass"));
        assert_eq!(
            after.resume_claimed_at, None,
            "the sweep released its claim"
        );
        assert_eq!(after.resume_claimed_by, None);

        // The resume worker consumes it as if the sweep had never been
        // there: its claim, then its spawn of the runner that applies
        // gate_b's recorded approve, with gate_b's mode.
        assert!(store
            .claim_resume(&rec.id, "resume-worker", chrono::Utc::now())
            .unwrap());
        let worker_argv = tmp.path().join("worker.argv.txt");
        let worker_exe = capture_script(&tmp.path().join("worker.sh"), &worker_argv);
        resume_one_run(Arc::clone(&store), rec.id.clone(), Some(worker_exe)).await;
        let consumed = poll_captured_argv(&worker_argv).await;
        assert_eq!(
            consumed.trim(),
            format!("workflow resume {} --if-unfinished --mode bypass", rec.id),
            "the resume worker's child: {consumed:?}"
        );
    }

    /// A gate-less marker on a run whose SOLE parked gate times out with
    /// `on_timeout: approve` is that gate's — a gate-less approve is refused
    /// on a multi-gate run, so the sole gate is the only one it can name (a
    /// pre-#706 binary's web approve, recorded on the marker alone). The
    /// hand-off's child carries its mode, and the spawn consumes it.
    /// Before, only a marker NAMING the gate counted: the gate-less one
    /// survived the hand-off (the sweep gave back only its lease), outlived
    /// the child's run — the resume worker lists a `Running` run only
    /// while a decision is recorded on it — and, once the run parked at a
    /// later gate, had the worker spawn a gate-less `workflow approve` that
    /// approved THAT gate as the marker's approver: a gate nobody approved.
    #[tokio::test]
    async fn a_sole_gate_hand_off_consumes_a_gate_less_marker_and_leaves_none_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().to_path_buf();
        let store = Arc::new(rupu_orchestrator::RunStore::new(global.join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: global.join("hosts"),
        };
        let now = chrono::Utc::now();
        let mut rec = overdue_gates_record("run_sweep_gate_less_marker", tmp.path(), &["gate_a"]);
        rec.resume_requested_at = Some(now - chrono::Duration::seconds(10));
        rec.resume_gate_id = None;
        rec.resume_approver = Some("web".into());
        rec.resume_mode = Some("bypass".into());
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: approve\n  - id: gate_c\n    approval: {}\n",
            )
            .unwrap();
        let (exe, argv_path, _copy) = handoff_script(tmp.path(), &store.root, &rec.id);

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            global,
        )
        .await;

        let argv = poll_captured_argv(&argv_path).await;
        assert_eq!(
            argv.trim(),
            format!("workflow approve {} --gate gate_a --mode bypass", rec.id),
            "the sole gate's child carries the gate-less marker's mode"
        );
        let after = store.load(&rec.id).unwrap();
        assert_eq!(
            after.resume_requested_at, None,
            "the marker was consumed with the spawn"
        );
        assert_eq!(after.resume_mode, None);
        assert_eq!(after.resume_approver, None);
        assert_eq!(after.resume_claimed_at, None);

        // The child approves gate_a, runs on, and the run parks at gate_c:
        // nothing is left for the resume worker to act on.
        store
            .approve_gate(&rec.id, "sweep", chrono::Utc::now(), Some("gate_a"))
            .unwrap();
        let mut parked_again = store.load(&rec.id).unwrap();
        parked_again.gate_decisions.clear();
        parked_again.status = RunStatus::AwaitingApproval;
        parked_again.awaiting = vec![rupu_orchestrator::runs::AwaitingGate {
            step_id: "gate_c".into(),
            prompt: None,
            since: chrono::Utc::now(),
            expires_at: None,
        }];
        parked_again.sync_awaiting_compat();
        store.update(&parked_again).unwrap();
        assert!(
            store
                .list_pending_resume(chrono::Utc::now())
                .unwrap()
                .is_empty(),
            "no stale marker is left to approve gate_c"
        );
    }

    /// The hand-off clears the marker it looked at — one naming its gate —
    /// under the run lock, and only while it is still that marker: a web
    /// approve of the sibling recorded between the hand-off's look and its
    /// claim overwrote the marker, so that one is kept and only the sweep's
    /// lease is given back, and the resume worker still starts gate_b's
    /// runner. Before, the clear was unconditional and wiped it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hand_off_keeps_a_marker_written_since_it_looked() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let now = chrono::Utc::now();
        let looked_at = now - chrono::Duration::seconds(10);
        let mut rec = overdue_gates_record("run_handoff_marker_since", tmp.path(), &["gate_a"]);
        rec.awaiting.push(rupu_orchestrator::runs::AwaitingGate {
            step_id: "gate_b".into(),
            prompt: Some("approve b?".into()),
            since: rec.started_at,
            expires_at: None,
        });
        rec.sync_awaiting_compat();
        // A marker naming gate_a (a pre-#706 binary's web approve of it).
        rec.resume_requested_at = Some(looked_at);
        rec.resume_gate_id = Some("gate_a".into());
        rec.resume_approver = Some("web".into());
        rec.resume_mode = Some("ask".into());
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: approve\n  - id: gate_b\n    approval: {}\n",
            )
            .unwrap();
        let (exe, argv_path, _copy) = handoff_script(tmp.path(), &store.root, &rec.id);

        // Another process holds the run lock; the hand-off looks at the
        // record (no lock) and waits at its claim. Under the lock, the web
        // approves gate_b — its decision recorded, the marker now gate_b's
        // — then releases after 300ms.
        let lock_path = store.root.join(&rec.id).join("run.json.lock");
        let other = rupu_orchestrator::RunStore::new(store.root.clone());
        let run_id = rec.id.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .unwrap();
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let mut current = other.load(&run_id).unwrap();
            current.awaiting.retain(|g| g.step_id != "gate_b");
            current.sync_awaiting_compat();
            current
                .gate_decisions
                .push(rupu_orchestrator::GateDecision {
                    step_id: "gate_b".into(),
                    verdict: rupu_orchestrator::GateVerdict::Approved,
                    via: "human".into(),
                    approver: Some("web".into()),
                    reason: None,
                    decided_at: now,
                });
            current.resume_requested_at = Some(now);
            current.resume_gate_id = Some("gate_b".into());
            current.resume_approver = Some("web".into());
            current.resume_mode = Some("bypass".into());
            other.update(&current).unwrap();
            drop(file);
        });
        locked_rx.recv().unwrap();

        assert!(
            hand_off_timed_out_approve(&store, &exe, "sweep-test", &rec.id, "gate_a", now).await,
            "gate_a handed off"
        );
        holder.join().unwrap();

        let argv = poll_captured_argv(&argv_path).await;
        assert_eq!(
            argv.trim(),
            format!("workflow approve {} --gate gate_a --mode ask", rec.id),
            "gate_a's child carries the marker the hand-off looked at"
        );
        let after = store.load(&rec.id).unwrap();
        assert_eq!(
            after.resume_requested_at,
            Some(now),
            "gate_b's web marker, written since, survives for the resume worker"
        );
        assert_eq!(after.resume_gate_id.as_deref(), Some("gate_b"));
        assert_eq!(after.resume_approver.as_deref(), Some("web"));
        assert_eq!(after.resume_mode.as_deref(), Some("bypass"));
        assert_eq!(
            after.resume_claimed_at, None,
            "the sweep gave back its lease"
        );
        assert_eq!(after.resume_claimed_by, None);
        assert_eq!(parked(&after), ["gate_a"]);
    }

    /// The resume worker's clear is the same conditional clear: it clears
    /// the marker it spawned for and keeps one written since — a web
    /// approve of the other gate recorded between the worker's look and
    /// its post-spawn clear — giving back only its lease, so the next tick
    /// still serves that marker. Before, the clear wiped it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_resume_worker_keeps_a_marker_written_since_it_looked() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let rec = multi_gate_resume_record("run_resume_worker_marker_since");
        store
            .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
            .unwrap();
        let looked_at = chrono::Utc::now();
        store
            .request_resume_approval(&rec.id, "web", Some("bypass"), looked_at, Some("gate_b"))
            .unwrap();
        assert!(store
            .claim_resume(&rec.id, "resume-worker", looked_at)
            .unwrap());
        let (exe, capture_path) = capture_exe(tmp.path());

        // Another process holds the run lock; the worker looks at the
        // record (no lock), spawns, and waits at its clear. Under the lock,
        // the web approves gate_a — the marker now gate_a's — then releases.
        let since = chrono::Utc::now();
        let lock_path = store.root.join(&rec.id).join("run.json.lock");
        let other = rupu_orchestrator::RunStore::new(store.root.clone());
        let run_id = rec.id.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .unwrap();
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let mut current = other.load(&run_id).unwrap();
            current.awaiting.retain(|g| g.step_id != "gate_a");
            current.sync_awaiting_compat();
            current
                .gate_decisions
                .push(rupu_orchestrator::GateDecision {
                    step_id: "gate_a".into(),
                    verdict: rupu_orchestrator::GateVerdict::Approved,
                    via: "human".into(),
                    approver: Some("web".into()),
                    reason: None,
                    decided_at: since,
                });
            current.resume_requested_at = Some(since);
            current.resume_gate_id = Some("gate_a".into());
            current.resume_approver = Some("web".into());
            current.resume_mode = Some("ask".into());
            other.update(&current).unwrap();
            drop(file);
        });
        locked_rx.recv().unwrap();

        resume_one_run(Arc::clone(&store), rec.id.clone(), Some(exe)).await;
        holder.join().unwrap();

        let captured = poll_captured_argv(&capture_path).await;
        assert_eq!(
            captured.trim(),
            format!("workflow resume {} --if-unfinished --mode bypass", rec.id),
            "the child was spawned for the marker the worker looked at"
        );
        let after = store.load(&rec.id).unwrap();
        assert_eq!(
            after.resume_requested_at,
            Some(since),
            "gate_a's web marker, written since, survives"
        );
        assert_eq!(after.resume_gate_id.as_deref(), Some("gate_a"));
        assert_eq!(after.resume_mode.as_deref(), Some("ask"));
        assert_eq!(
            after.resume_claimed_at, None,
            "the worker gave back its lease"
        );
        assert_eq!(
            after.gate_decisions.len(),
            2,
            "both decisions are the run's"
        );
        // The next tick serves it: a fresh claim is possible.
        assert!(store
            .claim_resume(&rec.id, "resume-worker", chrono::Utc::now())
            .unwrap());
    }

    /// A timed-out reject whose `on_reject` cleanup cannot even be set up
    /// (here: a config file that does not parse) still records the gate's
    /// `rejected` result: the gate is already gone from the set, the
    /// deferred hand-off resumes the run, and a DAG resumed without that
    /// result re-parks the gate with a fresh timeout. The chain's own
    /// steps are lost (logged), the decision is not.
    #[tokio::test]
    async fn a_reject_whose_cleanup_cannot_be_built_still_records_the_rejected_gate() {
        crate::test_support::ensure_crypto_provider();
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().to_path_buf();
        std::fs::write(global.join("config.toml"), "this = is not [toml\n").unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(global.join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: global.join("hosts"),
        };
        let rec = overdue_gates_record(
            "run_sweep_reject_no_chain",
            tmp.path(),
            &["gate_a", "gate_b"],
        );
        store
            .create(rec.clone(), GATE_A_APPROVE_GATE_B_REJECT_YAML)
            .unwrap();
        let (exe, _argv, copy_path) = handoff_script(tmp.path(), &store.root, &rec.id);

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            global,
        )
        .await;

        let rows = store.read_step_results(&rec.id).unwrap();
        assert!(
            rows.iter()
                .any(|r| r.step_id == "gate_b" && r.output.contains("\"rejected\"")),
            "gate_b's rejected result is recorded although its chain could not be built: {rows:?}"
        );
        let seen_by_child = poll_file(&copy_path).await;
        assert!(
            holds_gate_b_rejected(&seen_by_child),
            "the hand-off child reads it: {seen_by_child:?}"
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(parked(&reloaded), ["gate_a"]);
    }

    /// A DAG whose two gated paths each park a gate (`split`), so its gate
    /// decisions are path-scoped (spec §7). gate_b times out with
    /// `on_timeout: reject`.
    const SPLIT_GATE_B_TIMEOUT_REJECT_YAML: &str = "name: g\nsteps:\n  - id: fanout\n    split: [gate_a, gate_b]\n  - id: gate_a\n    approval: {}\n  - id: gate_b\n    approval:\n      timeout_seconds: 10\n      on_timeout: reject\n";

    /// A capture script standing in for the real `rupu` binary: appends its
    /// argv to `<dir>/captured_argv.txt` instead of running anything.
    /// Exec-ready before it is handed over ([`exec_ready_script`]).
    fn capture_exe(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let capture_path = dir.join("captured_argv.txt");
        let script = exec_ready_script(
            &dir.join("capture.sh"),
            &format!("echo \"$@\" >> {}\n", capture_path.display()),
        );
        (script, capture_path)
    }

    /// Spec §7: a web approval is recorded on the run itself, so the resume
    /// worker spawns `workflow resume` — the runner applies every recorded
    /// decision (two web approvals of two gates included) — rather than
    /// `workflow approve --gate`, which only carries one.
    #[tokio::test]
    async fn resume_worker_spawns_workflow_resume_for_recorded_gate_decisions() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let rec = multi_gate_resume_record("run_resume_worker_decided");
        store
            .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
            .unwrap();
        let now = chrono::Utc::now();
        store
            .request_resume_approval(&rec.id, "web", None, now, Some("gate_a"))
            .unwrap();
        store
            .request_resume_rejection(&rec.id, "web", "no", now, Some("gate_b"))
            .unwrap();

        let pending = store.list_pending_resume(now).unwrap();
        assert_eq!(pending.len(), 1, "both decisions wait for one runner");
        assert_eq!(pending[0].status, RunStatus::Running, "no gate is parked");
        assert_eq!(resume_subcommand(&pending[0]), "resume");

        let (exe, capture_path) = capture_exe(tmp.path());
        resume_one_run(Arc::clone(&store), rec.id.clone(), Some(exe)).await;
        let captured = poll_captured_argv(&capture_path).await;
        assert_eq!(
            captured.trim(),
            format!("workflow resume {} --if-unfinished", rec.id)
        );

        // The decisions are the run's, not the marker's: clearing it after
        // the spawn loses neither.
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_requested_at.is_none());
        assert_eq!(reloaded.gate_decisions.len(), 2);
    }

    #[test]
    fn resume_subcommand_keeps_approve_for_a_marker_with_no_recorded_decision() {
        let mut rec = multi_gate_resume_record("run_legacy_marker");
        rec.resume_gate_id = Some("gate_b".into());
        assert_eq!(resume_subcommand(&rec), "approve");
        rec.status = RunStatus::Paused;
        assert_eq!(resume_subcommand(&rec), "resume");
    }

    /// Spec §7: on a path-scoped run, gate_b's `on_timeout: reject` prunes
    /// only gate_b's path — the sweep records the rejection and spawns a
    /// runner (`workflow resume`) to apply it, instead of finalizing the
    /// run while gate_a is still parked.
    #[tokio::test]
    async fn run_gate_sweep_hands_a_path_scoped_timeout_rejection_to_a_runner() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        let now = chrono::Utc::now();
        let mut rec = multi_gate_resume_record("run_sweep_path_scoped_reject");
        rec.awaiting[1].since = now - chrono::Duration::seconds(120);
        rec.awaiting[1].expires_at = Some(now - chrono::Duration::seconds(30));
        rec.sync_awaiting_compat();
        store
            .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
            .unwrap();
        let (exe, capture_path) = capture_exe(tmp.path());

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;

        let captured = poll_captured_argv(&capture_path).await;
        assert_eq!(
            captured.trim(),
            format!("workflow resume {} --if-unfinished", rec.id)
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(
            reloaded.status,
            RunStatus::AwaitingApproval,
            "gate_a is still parked — gate_b's timeout must not end the run"
        );
        assert_eq!(reloaded.awaiting.len(), 1);
        assert_eq!(reloaded.awaiting[0].step_id, "gate_a");
        let decided = reloaded.pending_decision("gate_b").expect("gate_b decided");
        assert_eq!(decided.verdict, rupu_orchestrator::GateVerdict::Rejected);
        assert_eq!(decided.via, "timeout");
        assert!(
            reloaded.reject_cleanup_pending.is_none(),
            "the runner runs its chain"
        );
    }

    /// A recorded decision no runner is applying — the `workflow resume` a
    /// spawner started for it died before it claimed the run (its own
    /// rebuild failed on a config that did not parse) and the marker was
    /// consumed at the spawn — is re-requested once a runner's grace
    /// (`RESUME_LEASE`) has passed: the sweep sets the resume marker again,
    /// so the resume worker spawns `workflow resume` for it, whether no
    /// gate is parked (`Running`) or a sibling still is. A decision younger
    /// than the grace is left for the runner on its way; one on a run with
    /// a live runner, or a paused run, is not touched. Before, a decision
    /// stranded this way was never retried: the run sat `Running` for good.
    #[tokio::test]
    async fn run_gate_sweep_re_requests_a_runner_for_a_stranded_decision() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        // Never spawned: the sweep asks the resume worker, it starts nothing.
        let exe = std::env::current_exe().unwrap();
        let now = chrono::Utc::now();
        let stale = now - rupu_orchestrator::RunStore::RESUME_LEASE - chrono::Duration::seconds(1);
        let decision = |at: chrono::DateTime<chrono::Utc>| rupu_orchestrator::GateDecision {
            step_id: "gate_b".into(),
            verdict: rupu_orchestrator::GateVerdict::Rejected,
            via: "timeout".into(),
            approver: None,
            reason: Some("gate timed out".into()),
            decided_at: at,
        };
        let running_with = |id: &str, at| {
            let mut rec = multi_gate_resume_record(id);
            rec.status = RunStatus::Running;
            rec.awaiting.clear();
            rec.sync_awaiting_compat();
            rec.gate_decisions = vec![decision(at)];
            rec
        };

        // Stranded: nothing parked, no runner, no marker, decided a lease ago.
        let stranded = running_with("run_stranded_decision", stale);
        // Stranded while a sibling (gate_a, no timeout) is still parked.
        let mut sibling_parked = multi_gate_resume_record("run_stranded_sibling_parked");
        sibling_parked.awaiting.truncate(1);
        sibling_parked.sync_awaiting_compat();
        sibling_parked.gate_decisions = vec![decision(stale)];
        // Fresh: its runner is on its way.
        let fresh = running_with("run_fresh_decision", now);
        // A live runner is applying it.
        let mut live = running_with("run_live_runner_decision", stale);
        live.runner_pid = Some(std::process::id());
        // Paused by the operator: nothing is re-requested behind their back.
        let mut paused = running_with("run_paused_decision", stale);
        paused.status = RunStatus::Paused;
        for rec in [&stranded, &sibling_parked, &fresh, &live, &paused] {
            store
                .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
                .unwrap();
        }
        let _live_runner = store.register_runner(&live.id);

        run_gate_sweep(
            Arc::clone(&store),
            hosts.clone(),
            exe.clone(),
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;

        for (id, re_requested) in [
            (&stranded.id, true),
            (&sibling_parked.id, true),
            (&fresh.id, false),
            (&live.id, false),
            (&paused.id, false),
        ] {
            assert_eq!(
                store.load(id).unwrap().resume_requested_at.is_some(),
                re_requested,
                "{id}"
            );
        }
        let marked = store.load(&stranded.id).unwrap();
        assert_eq!(marked.status, RunStatus::Running);
        assert_eq!(marked.resume_approver.as_deref(), Some("sweep"));
        assert_eq!(
            marked.resume_gate_id, None,
            "the decisions name their gates"
        );
        assert_eq!(marked.resume_mode, None);
        assert_eq!(marked.gate_decisions.len(), 1, "the decision is untouched");
        // The resume worker lists both and spawns `workflow resume`.
        let pending = store.list_pending_resume(chrono::Utc::now()).unwrap();
        let mut ids: Vec<&str> = pending.iter().map(|r| r.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            ["run_stranded_decision", "run_stranded_sibling_parked"]
        );
        assert!(pending.iter().all(|r| resume_subcommand(r) == "resume"));

        // A second tick leaves the marker it set alone.
        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;
        assert_eq!(
            store.load(&stranded.id).unwrap().resume_requested_at,
            marked.resume_requested_at
        );
    }

    /// A re-request is made at most once per `RESUME_LEASE` per run: once
    /// the resume worker has consumed the marker (claimed, spawned, given
    /// it back) and the child it spawned died again, the next ticks do not
    /// re-request until a lease has passed since that attempt — the
    /// attempt is persisted on the record, and the grace is measured from
    /// the later of the decision and it. Before, every tick re-requested:
    /// a `workflow resume` spawned every 60s per stranded run for as long
    /// as the config stayed broken.
    #[tokio::test]
    async fn run_gate_sweep_re_requests_a_stranded_decision_at_most_once_per_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        let exe = std::env::current_exe().unwrap();
        let now = chrono::Utc::now();
        let stale = now - rupu_orchestrator::RunStore::RESUME_LEASE - chrono::Duration::seconds(1);
        let mut rec = multi_gate_resume_record("run_stranded_backoff");
        rec.status = RunStatus::Running;
        rec.awaiting.clear();
        rec.sync_awaiting_compat();
        rec.gate_decisions = vec![rupu_orchestrator::GateDecision {
            step_id: "gate_b".into(),
            verdict: rupu_orchestrator::GateVerdict::Rejected,
            via: "timeout".into(),
            approver: None,
            reason: Some("gate timed out".into()),
            decided_at: stale,
        }];
        store
            .create(rec.clone(), SPLIT_GATE_B_TIMEOUT_REJECT_YAML)
            .unwrap();
        let sweep = || {
            run_gate_sweep(
                Arc::clone(&store),
                hosts.clone(),
                exe.clone(),
                "sweep-test".to_string(),
                tmp.path().to_path_buf(),
            )
        };

        // Tick 1 re-requests; the worker consumes the marker and its child
        // dies before claiming the run (nothing on the record changes).
        sweep().await;
        let requested = store.load(&rec.id).unwrap();
        let marked_at = requested
            .resume_requested_at
            .expect("the first tick asks for a runner");
        assert!(store
            .claim_resume(&rec.id, "resume-worker", chrono::Utc::now())
            .unwrap());
        assert_eq!(
            store
                .clear_resume_if_marked_at(&rec.id, Some(marked_at))
                .unwrap(),
            rupu_orchestrator::runs::ResumeGiveBack::Cleared
        );

        // Ticks 2 and 3, seconds later: no new request until a lease has
        // passed since the attempt.
        sweep().await;
        sweep().await;
        let after = store.load(&rec.id).unwrap();
        assert_eq!(
            after.resume_requested_at, None,
            "the run is not re-requested again within the lease"
        );
        assert_eq!(after.resume_claimed_at, None);
        assert_eq!(after.gate_decisions.len(), 1, "the decision stays recorded");
    }

    /// A run whose gate was handed off this tick is not also re-requested:
    /// the hand-off's child becomes the run's runner and applies every
    /// recorded decision, a stranded sibling's included, so a re-request on
    /// top would only have the resume worker spawn a redundant `workflow
    /// resume` that hands off at once. Before, the re-request ran right
    /// after the hand-off gave back its claim, and found the run stranded.
    #[tokio::test]
    async fn run_gate_sweep_does_not_re_request_a_run_it_just_handed_off() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().to_path_buf();
        let store = Arc::new(rupu_orchestrator::RunStore::new(global.join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: global.join("hosts"),
        };
        let now = chrono::Utc::now();
        let stale = now - rupu_orchestrator::RunStore::RESUME_LEASE - chrono::Duration::seconds(1);
        // gate_a overdue with `on_timeout: approve`; gate_b's rejection was
        // recorded a lease ago and its runner never came.
        let mut rec =
            overdue_gates_record("run_sweep_handoff_no_rerequest", tmp.path(), &["gate_a"]);
        rec.gate_decisions = vec![rupu_orchestrator::GateDecision {
            step_id: "gate_b".into(),
            verdict: rupu_orchestrator::GateVerdict::Rejected,
            via: "timeout".into(),
            approver: None,
            reason: Some("gate timed out".into()),
            decided_at: stale,
        }];
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: fanout\n    split: [gate_a, gate_b]\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: approve\n  - id: gate_b\n    approval:\n      timeout_seconds: 10\n      on_timeout: reject\n",
            )
            .unwrap();
        let (exe, argv_path, _copy) = handoff_script(tmp.path(), &store.root, &rec.id);

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            global,
        )
        .await;

        let argv = poll_captured_argv(&argv_path).await;
        assert_eq!(
            argv.trim(),
            format!("workflow approve {} --gate gate_a", rec.id),
            "gate_a was handed off"
        );
        let after = store.load(&rec.id).unwrap();
        assert_eq!(
            after.resume_requested_at, None,
            "the handed-off child applies gate_b's decision; no re-request on top"
        );
        assert_eq!(after.resume_rerequested_at, None);
        assert_eq!(
            after.resume_claimed_at, None,
            "the hand-off gave back its lease"
        );
        assert_eq!(parked(&after), ["gate_a"]);
    }

    /// Single-gate parity: a legacy-shaped record (empty `awaiting`, only
    /// the derived-compat fields populated) with exactly ONE overdue gate
    /// must reach the SAME terminal routing the sweep reached before Task
    /// 5b-2a's per-gate loop existed.
    #[tokio::test]
    async fn run_gate_sweep_sole_overdue_gate_reaches_same_terminal_routing_as_before() {
        // The reject cleanup's opts rebuild builds SCM connectors: TLS
        // client construction needs the process-level crypto provider
        // `main` installs.
        crate::test_support::ensure_crypto_provider();
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        let exe = std::env::current_exe().unwrap();

        let now = chrono::Utc::now();
        let rec = rupu_orchestrator::RunRecord {
            customer: None,
            id: "run_sweep_sole_gate".into(),
            workflow_name: "g".into(),
            status: RunStatus::AwaitingApproval,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: tmp.path().to_path_buf(),
            transcript_dir: tmp.path().to_path_buf(),
            started_at: now - chrono::Duration::seconds(120),
            finished_at: None,
            final_output: None,
            error_message: None,
            awaiting: Vec::new(),
            awaiting_step_id: Some("gate_a".into()),
            approval_prompt: Some("approve a?".into()),
            awaiting_since: Some(now - chrono::Duration::seconds(120)),
            expires_at: Some(now - chrono::Duration::seconds(30)), // overdue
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
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        };
        store
            .create(rec.clone(), GATE_A_REJECT_GATE_B_NONE_YAML)
            .unwrap();

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(
            reloaded.status,
            RunStatus::Rejected,
            "a sole overdue gate must still finalize the whole run, same as before 5b-2a"
        );
        assert!(reloaded.awaiting.is_empty());
        assert!(reloaded.awaiting_step_id.is_none());
    }

    /// I-43: a spawn failure in the `ExpireApprove` arm must not clear the
    /// resume claim, or the very next sweep tick sees a free lease and
    /// re-spawns immediately — forever, at the sweep's cadence (default
    /// 60s), since nothing else ever flips the run out of
    /// `AwaitingApproval`. `exe` here is a path guaranteed not to exist, so
    /// `std::process::Command::spawn()` itself returns `Err` (the OS-level
    /// launch failure this test targets — not a child that launches and
    /// then exits nonzero).
    ///
    /// The binding assertion is about the SECOND tick: with the fix, the
    /// first failed spawn leaves `resume_claimed_at` set (claim retained),
    /// so the second tick's `claim_resume` sees a live lease and skips
    /// entirely — `resume_claimed_at` is unchanged between the two ticks.
    /// Pre-fix, the first tick clears the claim unconditionally, so the
    /// second tick re-claims (a fresh, later `resume_claimed_at`) and
    /// re-attempts the spawn.
    #[tokio::test]
    async fn run_gate_sweep_does_not_respawn_forever_after_spawn_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(rupu_orchestrator::RunStore::new(tmp.path().join("runs")));
        let hosts = rupu_workspace::HostStore {
            root: tmp.path().join("hosts"),
        };
        let exe = std::path::PathBuf::from("/nonexistent/rupu-gate-sweep-i43-test-binary");
        assert!(!exe.exists(), "test exe path must not exist");

        let now = chrono::Utc::now();
        let rec = rupu_orchestrator::RunRecord {
            customer: None,
            id: "run_sweep_spawn_fail".into(),
            workflow_name: "g".into(),
            status: RunStatus::AwaitingApproval,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: tmp.path().to_path_buf(),
            transcript_dir: tmp.path().to_path_buf(),
            started_at: now - chrono::Duration::seconds(120),
            finished_at: None,
            final_output: None,
            error_message: None,
            awaiting: Vec::new(),
            awaiting_step_id: Some("gate_a".into()),
            approval_prompt: Some("approve a?".into()),
            awaiting_since: Some(now - chrono::Duration::seconds(120)),
            expires_at: Some(now - chrono::Duration::seconds(30)), // overdue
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
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        };
        // Single gate, `on_timeout: approve` — must route to `ExpireApprove`.
        store
            .create(
                rec.clone(),
                "name: g\nsteps:\n  - id: gate_a\n    approval:\n      timeout_seconds: 10\n      on_timeout: approve\n",
            )
            .unwrap();

        run_gate_sweep(
            Arc::clone(&store),
            hosts.clone(),
            exe.clone(),
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;

        let after_tick1 = store.load(&rec.id).unwrap();
        assert_eq!(
            after_tick1.status,
            RunStatus::AwaitingApproval,
            "the gate is still genuinely parked after a failed spawn — nothing resolved it"
        );
        let claimed_after_tick1 = after_tick1.resume_claimed_at;
        assert!(
            claimed_after_tick1.is_some(),
            "a spawn failure must NOT clear the resume claim — it must leave the lease in \
             place so the existing RESUME_LEASE TTL backs off the next reclaim, instead of \
             clearing it and inviting an immediate re-spawn on the very next tick"
        );

        run_gate_sweep(
            Arc::clone(&store),
            hosts,
            exe,
            "sweep-test".to_string(),
            tmp.path().to_path_buf(),
        )
        .await;

        let after_tick2 = store.load(&rec.id).unwrap();
        assert_eq!(
            after_tick2.resume_claimed_at, claimed_after_tick1,
            "the second tick must see a still-live lease and skip re-claiming/re-spawning \
             entirely — a changed resume_claimed_at means it re-claimed, which means it \
             re-spawned, which is the unbounded-respawn bug"
        );
        assert_eq!(after_tick2.status, RunStatus::AwaitingApproval);
    }

    /// Plan 4 gate sweep: the pure classifier's full truth table. `expired`
    /// only matters for `AwaitingApproval`; `pid_alive` only for
    /// `Running`/`Pending`; `is_remote` short-circuits everything to `Skip`.
    #[test]
    fn sweep_decision_truth_table() {
        // AwaitingApproval + expired: routed by on_timeout.
        assert_eq!(
            sweep_decision(
                RunStatus::AwaitingApproval,
                Some(TimeoutAction::Reject),
                true,
                None,
                false
            ),
            SweepAction::ExpireThenCleanupReject
        );
        assert_eq!(
            sweep_decision(
                RunStatus::AwaitingApproval,
                Some(TimeoutAction::Approve),
                true,
                None,
                false
            ),
            SweepAction::ExpireApprove
        );
        assert_eq!(
            sweep_decision(
                RunStatus::AwaitingApproval,
                Some(TimeoutAction::Fail),
                true,
                None,
                false
            ),
            SweepAction::Skip
        );
        assert_eq!(
            sweep_decision(RunStatus::AwaitingApproval, None, true, None, false),
            SweepAction::Skip
        );
        // AwaitingApproval but not expired → Skip regardless of policy.
        assert_eq!(
            sweep_decision(
                RunStatus::AwaitingApproval,
                Some(TimeoutAction::Reject),
                false,
                None,
                false
            ),
            SweepAction::Skip
        );
        // Remote-owned awaiting run: never touched by the local sweep.
        assert_eq!(
            sweep_decision(
                RunStatus::AwaitingApproval,
                Some(TimeoutAction::Reject),
                true,
                None,
                true
            ),
            SweepAction::Skip
        );

        // Running/Pending: reap only a dead LOCAL pid.
        assert_eq!(
            sweep_decision(RunStatus::Running, None, false, Some(false), false),
            SweepAction::Reap
        );
        assert_eq!(
            sweep_decision(RunStatus::Pending, None, false, Some(false), false),
            SweepAction::Reap
        );
        // Dead pid but remote-owned → Skip (local pid check is meaningless).
        assert_eq!(
            sweep_decision(RunStatus::Running, None, false, Some(false), true),
            SweepAction::Skip
        );
        // Alive pid → Skip.
        assert_eq!(
            sweep_decision(RunStatus::Running, None, false, Some(true), false),
            SweepAction::Skip
        );
        // No recorded pid (unknown liveness) → Skip.
        assert_eq!(
            sweep_decision(RunStatus::Running, None, false, None, false),
            SweepAction::Skip
        );

        // Terminal / paused / other → always Skip.
        for status in [
            RunStatus::Completed,
            RunStatus::Failed,
            RunStatus::Rejected,
            RunStatus::Cancelled,
            RunStatus::Paused,
        ] {
            assert_eq!(
                sweep_decision(
                    status,
                    Some(TimeoutAction::Reject),
                    true,
                    Some(false),
                    false
                ),
                SweepAction::Skip
            );
        }
    }

    /// T6 (dogfood-autoflows): the shared loop body must invoke the
    /// injected tick fn once per interval, N times over N intervals. No
    /// real autoflow reconciler or cron tick runs here — the tick fn is a
    /// plain counter that flips the SAME `watch` channel the loop is
    /// already select!-ing on once it's been called `N` times, so the
    /// test is deterministic (no wall-clock race): the loop's next
    /// `shutdown.changed()` observes the flip immediately and exits.
    #[tokio::test]
    async fn run_periodic_tick_invokes_injected_fn_once_per_interval_until_shutdown() {
        const N: usize = 3;
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_tick = Arc::clone(&counter);
        let shutdown_tx_for_tick = shutdown_tx.clone();

        run_periodic_tick(
            "test-loop",
            true,
            Duration::from_millis(1),
            shutdown_rx,
            move || {
                let counter = Arc::clone(&counter_for_tick);
                let shutdown_tx = shutdown_tx_for_tick.clone();
                async move {
                    let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    if n >= N {
                        let _ = shutdown_tx.send(true);
                    }
                }
            },
        )
        .await;

        assert_eq!(counter.load(Ordering::SeqCst), N);
    }

    /// Exercise the real empty-home reconciler on Tokio's normal worker stack.
    /// A timer-only mock missed the stack overflow in nested producer futures.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn run_periodic_tick_real_autoflow_fits_default_worker_stack() {
        let _environment = crate::test_support::ENV_LOCK.lock().await;
        crate::test_support::ensure_crypto_provider();
        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("RUPU_HOME", value),
                    None => std::env::remove_var("RUPU_HOME"),
                }
            }
        }
        let home = tempfile::tempdir().unwrap();
        let _restore = RestoreHome(std::env::var_os("RUPU_HOME"));
        std::env::set_var("RUPU_HOME", home.path());
        let context = rupu_runtime::managed_work::Context::activate(
            home.path(),
            "832a4e4d-747a-409c-b110-5a7b1d790723",
        )
        .unwrap();
        // Both ordinary CP and app-owned CP take this same timer path. No
        // repository is registered and this resolver has no external secrets.
        for owner in [None, Some(context.clone())] {
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let completed = Arc::new(AtomicUsize::new(0));
            let observed = completed.clone();
            let resolver: Arc<dyn rupu_auth::CredentialResolver> =
                Arc::new(rupu_auth::in_memory::InMemoryResolver::new());
            let periodic = run_periodic_tick(
                "real-empty-autoflow",
                true,
                Duration::from_millis(1),
                shutdown_rx,
                move || {
                    let resolver = resolver.clone();
                    let completed = completed.clone();
                    let shutdown_tx = shutdown_tx.clone();
                    async move {
                        let tick = crate::cmd::autoflow_runtime::tick_with_resolver(resolver);
                        assert!(
                            std::mem::size_of_val(&tick) < 64 * 1024,
                            "timer tick must leave headroom on the normal worker stack"
                        );
                        let report = tick.await.expect("empty autoflow tick");
                        assert_eq!(report, crate::cmd::autoflow_runtime::TickReport::default());
                        if completed.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
                            shutdown_tx.send(true).unwrap();
                        }
                    }
                },
            );
            let task = tokio::spawn(rupu_runtime::managed_work::scope(owner, periodic));
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("three real ticks must finish")
                .expect("periodic worker must remain alive");
            assert_eq!(observed.load(Ordering::SeqCst), 3);
        }
        assert_eq!(context.snapshot(32).unwrap().total_unresolved, 0);
    }

    /// T6: `enabled: false` must be a hard off switch — the injected tick
    /// fn never runs, not even once, and the loop returns immediately
    /// instead of hanging.
    #[tokio::test]
    async fn run_periodic_tick_disabled_never_invokes_injected_fn() {
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_tick = Arc::clone(&counter);

        run_periodic_tick(
            "test-loop-disabled",
            false,
            Duration::from_millis(1),
            shutdown_rx,
            move || {
                let counter = Arc::clone(&counter_for_tick);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    // ── I-35: every reject/cancel path must run the on_reject chain ──
    //
    // Pre-fix, `RunStore::reject_gate`'s explicit-reject branch (the one
    // CP web, `LocalHostConnector`/`HttpHostConnector`, the rupu-app
    // executor, and `RunStore::cancel` all bottom out in) recorded NO
    // marker at all, and this sweep had no arm looking for one — so a
    // web/app/cancel reject's `on_reject` chain (and the gate decision
    // `run_reject_cleanup` is the only caller of `emit_gate_result` for)
    // never ran, no matter how many sweep ticks fired. These tests drive
    // the REAL `build_reject_cleanup_opts`/`run_reject_cleanup` path (not
    // a test-double factory) via the `RUPU_MOCK_PROVIDER_SCRIPT` seam
    // (`crates/rupu-runtime/src/provider_factory.rs`), mirroring
    // `crates/rupu-cli/tests/serial/workflow_runs_no_side_effects.rs`'s fixture
    // shape: a real `write_file` tool call is the only reliable proof the
    // chain genuinely executed, as opposed to merely flipping a flag.

    /// The on_reject chain's only step: write a marker file via the real
    /// `write_file` tool. Its existence on disk is the proof the chain
    /// really ran (not just that some in-memory flag flipped).
    const I35_WRITE_SCRIPT: &str = r#"
[
  { "AssistantToolUse": { "text": null, "tool_id": "call_1", "tool_name": "write_file", "tool_input": {"path": "reject_cleanup_marker.txt", "content": "cleanup ran"}, "stop": "tool_use" } },
  { "AssistantText": { "text": "done", "stop": "end_turn" } }
]
"#;

    const I35_WRITER_AGENT: &str = "---\nname: writer\nprovider: anthropic\nmodel: claude-sonnet-4-6\nmaxTurns: 2\ntools: [write_file]\n---\nyou write files.";

    /// A single gate whose `on_reject` chain runs the `writer` agent above.
    const I35_WORKFLOW_NONEMPTY_CHAIN: &str = "name: g\nsteps:\n  - id: gate\n    approval:\n      prompt: \"Approve?\"\n      on_reject:\n        - id: cleanup\n          agent: writer\n          prompt: \"cleanup after reject\"\n";

    /// Same shape, but no `on_reject:` at all — Test 3's empty-chain,
    /// must-not-spin case.
    const I35_WORKFLOW_EMPTY_CHAIN: &str =
        "name: g\nsteps:\n  - id: gate\n    approval:\n      prompt: \"Approve?\"\n";

    /// `<tmp>/home` (a `RUPU_HOME` with the `writer` agent) + `<tmp>/workspace`
    /// (the run's workspace — must exist on disk for `project_root_for`'s
    /// `canonicalize`, but needs no `.rupu/` of its own: `rebuild_opts_from_disk`
    /// re-parses the workflow from the PERSISTED SNAPSHOT `store.create` was
    /// given, never from a project directory).
    fn i35_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("agents")).unwrap();
        std::fs::write(home.join("agents/writer.md"), I35_WRITER_AGENT).unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        (tmp, home, workspace)
    }

    /// An `AwaitingApproval` run parked at `gate`, workspace-bound to
    /// `workspace`, ready for an explicit reject/cancel. Caller still needs
    /// to `store.create(rec, <yaml>)` with whichever chain (non-empty or
    /// empty) the test needs.
    fn i35_awaiting_record(id: &str, workspace: &std::path::Path) -> rupu_orchestrator::RunRecord {
        use rupu_orchestrator::runs::AwaitingGate;
        let now = chrono::Utc::now();
        let mut rec = rupu_orchestrator::RunRecord {
            customer: None,
            id: id.into(),
            workflow_name: "g".into(),
            status: RunStatus::AwaitingApproval,
            inputs: std::collections::BTreeMap::new(),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: workspace.to_path_buf(),
            transcript_dir: workspace.join(".rupu/transcripts"),
            started_at: now,
            finished_at: None,
            final_output: None,
            error_message: None,
            awaiting: vec![AwaitingGate {
                step_id: "gate".into(),
                prompt: Some("Approve?".into()),
                since: now,
                expires_at: None,
            }],
            awaiting_step_id: None,
            approval_prompt: None,
            awaiting_since: None,
            expires_at: None,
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
            loop_progress: Default::default(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        };
        rec.sync_awaiting_compat();
        rec
    }

    /// Test 1: reject via the WEB API handler (`POST /api/runs/:id/reject`
    /// against a real spawned `rupu-cp` server), not the CLI. The web
    /// handler must leave the chain to the sweep; the sweep must then
    /// actually run it (real filesystem side effect) AND record the gate's
    /// rejected decision. Pre-fix, the marker file never appears no matter
    /// how many sweep ticks run, because `reject_gate` recorded no marker
    /// for the sweep to find.
    #[test]
    fn web_reject_leaves_marker_sweep_runs_cleanup_and_records_gate_decision() {
        crate::test_support::on_main_sized_stack(|| async {
            let _guard = crate::test_support::ENV_LOCK.lock().await;
            crate::test_support::ensure_crypto_provider();

            let (_tmp, home, workspace) = i35_fixture();
            let rec = i35_awaiting_record("run_i35_web_reject", &workspace);

            let app_state =
                rupu_cp::state::AppState::new(home.clone(), rupu_config::PricingConfig::default());
            app_state
                .run_store
                .create(rec.clone(), I35_WORKFLOW_NONEMPTY_CHAIN)
                .unwrap();

            let app = rupu_cp::server::router(app_state.clone(), None);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });

            let client = rupu_netflow::http::client_with(
                rupu_netflow::FlowCtx::system(rupu_netflow::Origin::Cp),
                reqwest::Client::builder(),
                Arc::new(rupu_netflow::NullSink),
            )
            .expect("test client build");
            let resp = client
                .post(format!("http://{addr}/api/runs/{}/reject", rec.id))
                .json(&serde_json::json!({ "reason": "not today" }))
                .send()
                .await
                .expect("reject request should succeed");
            assert!(
                resp.status().is_success(),
                "POST /api/runs/:id/reject returned {}",
                resp.status()
            );

            // Immediately after the web reject: the run is terminally
            // Rejected, the cleanup-pending marker IS set, but the chain has
            // NOT run yet (no marker file, no gate StepResult) — the web
            // handler itself must not run a workflow runtime.
            let after_reject = app_state.run_store.load(&rec.id).unwrap();
            assert_eq!(after_reject.status, RunStatus::Rejected);
            assert!(
                after_reject.reject_cleanup_pending.is_some(),
                "web reject must leave the on_reject cleanup-pending marker for the sweep"
            );
            assert!(
                !workspace.join("reject_cleanup_marker.txt").exists(),
                "the web reject handler itself must not run the on_reject chain synchronously"
            );

            // Run the deferred worker for the marker above.
            let hosts = rupu_workspace::HostStore {
                root: home.join("hosts"),
            };
            let exe = std::env::current_exe().unwrap();
            std::env::set_var("RUPU_HOME", &home);
            std::env::set_var("RUPU_MOCK_PROVIDER_SCRIPT", I35_WRITE_SCRIPT);
            run_gate_sweep(
                Arc::clone(&app_state.run_store),
                hosts,
                exe,
                "test-worker".into(),
                home.clone(),
            )
            .await;
            std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
            std::env::remove_var("RUPU_HOME");

            assert!(
                workspace.join("reject_cleanup_marker.txt").exists(),
                "the sweep must have run the on_reject chain for real"
            );
            let after_sweep = app_state.run_store.load(&rec.id).unwrap();
            assert!(
                after_sweep.reject_cleanup_pending.is_none(),
                "the sweep must clear the marker once cleanup succeeds"
            );
            let step_results = app_state.run_store.read_step_results(&rec.id).unwrap();
            let gate_record = step_results
                .iter()
                .find(|r| r.step_id == "gate")
                .expect("the gate's rejected decision must be recorded");
            let gate_output: serde_json::Value = serde_json::from_str(&gate_record.output).unwrap();
            assert_eq!(gate_output["decision"], "rejected");
        });
    }

    /// Test 2: `RunStore::cancel` on an `AwaitingApproval` run — the path
    /// behind BOTH `rupu workflow cancel` and the CP web `/cancel` control
    /// — must reach the same deferred-cleanup fate as an explicit reject:
    /// `cancel` rejects internally (`RunStore::reject`), which is the same
    /// `reject_gate` explicit-reject branch the web reject handler above
    /// goes through, so the marker + sweep mechanism covers it "for free".
    #[test]
    fn cancel_on_awaiting_approval_run_leaves_marker_sweep_runs_cleanup() {
        crate::test_support::on_main_sized_stack(|| async {
            let _guard = crate::test_support::ENV_LOCK.lock().await;
            crate::test_support::ensure_crypto_provider();

            let (_tmp, home, workspace) = i35_fixture();
            let store = Arc::new(rupu_orchestrator::RunStore::new(home.join("runs")));
            let rec = i35_awaiting_record("run_i35_cancel", &workspace);
            store
                .create(rec.clone(), I35_WORKFLOW_NONEMPTY_CHAIN)
                .unwrap();

            let outcome = store
                .cancel(
                    &rec.id,
                    "operator",
                    "cancelled by operator",
                    chrono::Utc::now(),
                )
                .expect("cancel of an AwaitingApproval run should succeed");
            assert!(matches!(
                outcome,
                rupu_orchestrator::runs::CancelOutcome::RejectedAwaitingApproval
            ));

            let after_cancel = store.load(&rec.id).unwrap();
            assert_eq!(after_cancel.status, RunStatus::Rejected);
            assert!(
            after_cancel.reject_cleanup_pending.is_some(),
            "cancelling a paused run must leave the on_reject cleanup-pending marker for the sweep"
        );
            assert!(!workspace.join("reject_cleanup_marker.txt").exists());

            let hosts = rupu_workspace::HostStore {
                root: home.join("hosts"),
            };
            let exe = std::env::current_exe().unwrap();
            std::env::set_var("RUPU_HOME", &home);
            std::env::set_var("RUPU_MOCK_PROVIDER_SCRIPT", I35_WRITE_SCRIPT);
            run_gate_sweep(
                Arc::clone(&store),
                hosts,
                exe,
                "test-worker".into(),
                home.clone(),
            )
            .await;
            std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
            std::env::remove_var("RUPU_HOME");

            assert!(
                workspace.join("reject_cleanup_marker.txt").exists(),
                "the sweep must have run the cancelled run's on_reject chain for real"
            );
            assert!(store
                .load(&rec.id)
                .unwrap()
                .reject_cleanup_pending
                .is_none());
            let step_results = store.read_step_results(&rec.id).unwrap();
            assert!(step_results.iter().any(|r| r.step_id == "gate"));
        });
    }

    /// Test 3: a rejected run with an EMPTY `on_reject` chain must not
    /// spin — `run_reject_cleanup` unconditionally records the gate's
    /// decision even with zero chain steps, so the sweep clears the marker
    /// on its very first tick. A second tick must be a silent no-op: no
    /// error, and — the concrete, checkable proof nothing re-ran — the
    /// gate's `StepResult` is not duplicated in `step_results.jsonl`.
    #[test]
    fn empty_on_reject_chain_clears_marker_and_does_not_reprocess_on_next_tick() {
        crate::test_support::on_main_sized_stack(|| async {
            let _guard = crate::test_support::ENV_LOCK.lock().await;
            crate::test_support::ensure_crypto_provider();

            let (_tmp, home, workspace) = i35_fixture();
            let store = Arc::new(rupu_orchestrator::RunStore::new(home.join("runs")));
            let rec = i35_awaiting_record("run_i35_empty_chain", &workspace);
            store.create(rec.clone(), I35_WORKFLOW_EMPTY_CHAIN).unwrap();

            store
                .reject_gate(&rec.id, "web", "not needed", chrono::Utc::now(), None)
                .expect("reject should succeed");
            assert!(store
                .load(&rec.id)
                .unwrap()
                .reject_cleanup_pending
                .is_some());

            let hosts = rupu_workspace::HostStore {
                root: home.join("hosts"),
            };
            let exe = std::env::current_exe().unwrap();
            std::env::set_var("RUPU_HOME", &home);

            // Tick 1: clears the marker and records the gate's decision even
            // though the chain has zero steps.
            run_gate_sweep(
                Arc::clone(&store),
                hosts.clone(),
                exe.clone(),
                "test-worker".into(),
                home.clone(),
            )
            .await;
            let after_first = store.load(&rec.id).unwrap();
            assert!(
                after_first.reject_cleanup_pending.is_none(),
                "an empty on_reject chain must still clear the marker on the first tick"
            );
            let after_first_results = store.read_step_results(&rec.id).unwrap();
            let gate_rows = after_first_results
                .iter()
                .filter(|r| r.step_id == "gate")
                .count();
            assert_eq!(
                gate_rows, 1,
                "the gate's decision must be recorded exactly once"
            );

            // Tick 2: the marker is gone, so this must be a silent no-op — no
            // second "gate" row appended (the pre-fix-shaped failure mode this
            // guards against: a marker that keeps matching and re-running the
            // chain every tick because the sweep matched on `status ==
            // Rejected` instead of the marker).
            run_gate_sweep(
                Arc::clone(&store),
                hosts,
                exe,
                "test-worker".into(),
                home.clone(),
            )
            .await;
            std::env::remove_var("RUPU_HOME");

            let after_second_results = store.read_step_results(&rec.id).unwrap();
            let gate_rows_after_second = after_second_results
                .iter()
                .filter(|r| r.step_id == "gate")
                .count();
            assert_eq!(
                gate_rows_after_second, 1,
                "a second sweep tick must not reprocess an already-cleared marker"
            );
        });
    }

    /// A sole gate whose `on_timeout: reject` chain runs the `writer` agent
    /// above — the chain's one step leaves `reject_cleanup_marker.txt`.
    const I35_WORKFLOW_TIMEOUT_REJECT_CHAIN: &str = "name: g\nsteps:\n  - id: gate\n    approval:\n      prompt: \"Approve?\"\n      timeout_seconds: 10\n      on_timeout: reject\n      on_reject:\n        - id: cleanup\n          agent: writer\n          prompt: \"cleanup after reject\"\n";

    /// `(gate rows recording a rejection, cleanup rows)` in the run's
    /// `step_results.jsonl`.
    fn rejected_and_cleanup_rows(
        store: &rupu_orchestrator::RunStore,
        run_id: &str,
    ) -> (usize, usize) {
        let rows = store.read_step_results(run_id).unwrap();
        let rejected = rows
            .iter()
            .filter(|r| r.step_id == "gate")
            .filter(|r| {
                serde_json::from_str::<serde_json::Value>(&r.output)
                    .is_ok_and(|o| o["decision"] == "rejected")
            })
            .count();
        let cleanup = rows.iter().filter(|r| r.step_id == "cleanup").count();
        (rejected, cleanup)
    }

    /// A timed-out reject whose `on_reject` chain cannot be built (here: a
    /// config that does not parse) is retried once it can be: the sweep
    /// records the gate's rejected row and leaves the cleanup-pending
    /// marker (I-35's retry mechanism), the tick after the config is fixed
    /// runs the chain exactly once — one `cleanup` row, still one
    /// `rejected` row, the marker cleared — and the tick after that runs
    /// nothing. Before, nothing re-detected the gate: the chain was lost
    /// for good, with only a warn line to show for it.
    #[test]
    fn a_timed_out_reject_whose_chain_could_not_be_built_runs_it_once_the_config_parses() {
        crate::test_support::on_main_sized_stack(|| async {
            let _guard = crate::test_support::ENV_LOCK.lock().await;
            crate::test_support::ensure_crypto_provider();

            let (_tmp, home, workspace) = i35_fixture();
            let store = Arc::new(rupu_orchestrator::RunStore::new(home.join("runs")));
            let now = chrono::Utc::now();
            let mut rec = i35_awaiting_record("run_i35_timeout_retry", &workspace);
            rec.awaiting[0].since = now - chrono::Duration::seconds(120);
            rec.awaiting[0].expires_at = Some(now - chrono::Duration::seconds(30));
            rec.sync_awaiting_compat();
            store
                .create(rec.clone(), I35_WORKFLOW_TIMEOUT_REJECT_CHAIN)
                .unwrap();
            std::fs::write(home.join("config.toml"), "this = is not [toml\n").unwrap();
            let hosts = rupu_workspace::HostStore {
                root: home.join("hosts"),
            };
            let exe = std::env::current_exe().unwrap();
            std::env::set_var("RUPU_HOME", &home);
            std::env::set_var("RUPU_MOCK_PROVIDER_SCRIPT", I35_WRITE_SCRIPT);

            // Tick 1: the config does not parse, so the chain cannot be set up.
            run_gate_sweep(
                Arc::clone(&store),
                hosts.clone(),
                exe.clone(),
                "test-worker".into(),
                home.clone(),
            )
            .await;
            let after_first = store.load(&rec.id).unwrap();
            assert_eq!(after_first.status, RunStatus::Rejected);
            assert_eq!(
                rejected_and_cleanup_rows(&store, &rec.id),
                (1, 0),
                "the gate's rejected row is recorded; its chain is not run"
            );
            let marker = after_first
                .reject_cleanup_pending
                .clone()
                .expect("the chain is left to a later tick");
            assert_eq!(marker.step_id, "gate");
            assert_eq!(marker.via, "timeout");
            assert_eq!(marker.approver, None);
            assert!(!workspace.join("reject_cleanup_marker.txt").exists());

            // The config is fixed: tick 2 runs the chain, once.
            std::fs::remove_file(home.join("config.toml")).unwrap();
            run_gate_sweep(
                Arc::clone(&store),
                hosts.clone(),
                exe.clone(),
                "test-worker".into(),
                home.clone(),
            )
            .await;
            assert!(
                workspace.join("reject_cleanup_marker.txt").exists(),
                "the chain ran for real once the config parsed"
            );
            assert_eq!(
                rejected_and_cleanup_rows(&store, &rec.id),
                (1, 1),
                "the chain ran once, and the rejected row was not written a second time"
            );
            assert!(
                store
                    .load(&rec.id)
                    .unwrap()
                    .reject_cleanup_pending
                    .is_none(),
                "the marker is consumed by the retry"
            );

            // Tick 3: nothing is left to retry.
            run_gate_sweep(
                Arc::clone(&store),
                hosts,
                exe,
                "test-worker".into(),
                home.clone(),
            )
            .await;
            std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
            std::env::remove_var("RUPU_HOME");
            assert_eq!(rejected_and_cleanup_rows(&store, &rec.id), (1, 1));
        });
    }

    // ── Task 9: automatic ASN table refresh on the sweep tick ──

    #[test]
    fn asn_refresh_is_skipped_when_auto_refresh_is_off() {
        let cfg = rupu_config::NetflowConfig {
            asn_auto_refresh: false,
            ..Default::default()
        };
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(!should_refresh_asn(&cfg, &tmp.path().join("asn.db")));
    }

    #[test]
    fn asn_refresh_is_requested_when_the_table_is_missing() {
        let cfg = rupu_config::NetflowConfig::default();
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(should_refresh_asn(&cfg, &tmp.path().join("asn.db")));
    }

    #[test]
    fn asn_refresh_is_skipped_for_a_fresh_table() {
        let cfg = rupu_config::NetflowConfig::default();
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("asn.db");
        std::fs::write(&path, b"{}").unwrap();
        assert!(!should_refresh_asn(&cfg, &path));
    }

    // ── Fix round 1, Finding 1: single-flight guard against overlapping
    // downloads racing on AsnTable::write's fixed temp filename ──

    #[test]
    fn asn_refresh_single_flight_guard_admits_only_one_claimant_until_released() {
        // A fresh, local guard — never touches the process-wide static —
        // so this test has no interference with any other test in the
        // binary regardless of parallel test execution.
        let guard = AtomicBool::new(false);
        assert!(
            try_claim_asn_refresh(&guard),
            "first claim while unclaimed must succeed"
        );
        assert!(
            !try_claim_asn_refresh(&guard),
            "a second claim while one refresh is in flight must fail — this is exactly \
             the race that would otherwise let two overlapping downloads corrupt \
             AsnTable::write's shared <path>.db.tmp"
        );

        // Release on the FAILURE path must also free the guard — the
        // production spawn releases on both Ok and Err arms so a failed
        // refresh can never wedge future refreshes shut.
        guard.store(false, Ordering::Release);
        assert!(
            try_claim_asn_refresh(&guard),
            "claiming must succeed again once released"
        );
    }

    // ── Fix round 1, Finding 2: gate_sweep_enabled must not silently gate
    // the ASN refresh check ──

    #[test]
    fn sweep_loop_stays_enabled_for_asn_refresh_when_gate_sweep_is_disabled() {
        let cp_cfg = rupu_config::CpConfig {
            gate_sweep_enabled: false,
            ..Default::default()
        };
        let netflow_cfg = rupu_config::NetflowConfig {
            asn_auto_refresh: true,
            ..Default::default()
        };
        assert!(
            sweep_loop_enabled(&cp_cfg, &netflow_cfg),
            "an operator who disables gate-timeout enforcement but leaves ASN \
             auto-refresh on (the default for both) must still reach the ASN \
             refresh check every tick"
        );
    }

    #[test]
    fn sweep_loop_disables_when_both_gate_sweep_and_asn_auto_refresh_are_off() {
        let cp_cfg = rupu_config::CpConfig {
            gate_sweep_enabled: false,
            ..Default::default()
        };
        let netflow_cfg = rupu_config::NetflowConfig {
            asn_auto_refresh: false,
            ..Default::default()
        };
        assert!(!sweep_loop_enabled(&cp_cfg, &netflow_cfg));
    }

    #[test]
    fn sweep_tick_runs_when_only_the_agentiflow_reaper_is_on() {
        let cp_cfg = rupu_config::CpConfig {
            gate_sweep_enabled: false,
            ..Default::default()
        };
        let netflow_cfg = rupu_config::NetflowConfig {
            asn_auto_refresh: false,
            ..Default::default()
        };
        let reaper = |reaper_enabled| rupu_config::AgentiflowConfig {
            reaper_enabled,
            ..Default::default()
        };
        // Gate sweep off + ASN refresh off + reaper on: the loop must exist,
        // or a CP-only operator who turned those two off never gets a reap.
        assert!(sweep_or_reaper_enabled(
            &cp_cfg,
            &netflow_cfg,
            &reaper(true)
        ));
        // Every duty off: no loop.
        assert!(!sweep_or_reaper_enabled(
            &cp_cfg,
            &netflow_cfg,
            &reaper(false)
        ));
        // The reaper being off must not turn off a loop another duty needs.
        let gate = rupu_config::CpConfig::default();
        assert!(sweep_or_reaper_enabled(&gate, &netflow_cfg, &reaper(false)));
        let asn = rupu_config::NetflowConfig {
            asn_auto_refresh: true,
            ..Default::default()
        };
        assert!(sweep_or_reaper_enabled(&cp_cfg, &asn, &reaper(false)));
    }
}

#[cfg(test)]
mod build_cache_tests {
    use super::BuildCache;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A build in progress holds the lock of nobody: a cached key answers
    /// at once, and another key's build runs alongside it.
    #[test]
    fn a_slow_build_holds_up_neither_a_cached_key_nor_another_build() {
        let cache = std::sync::Arc::new(BuildCache::<u32>::new());
        cache.get_or_build("cached", || Ok::<_, ()>(1)).unwrap();
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        let slow = {
            let cache = std::sync::Arc::clone(&cache);
            std::thread::spawn(move || {
                cache
                    .get_or_build("slow", || {
                        entered_tx.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(30)).unwrap();
                        Ok::<_, ()>(2)
                    })
                    .unwrap()
            })
        };
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        // While "slow" builds: the cached key, and another key's build,
        // finish (each would deadlock if the build held the lock).
        let (done_tx, done) = mpsc::channel();
        {
            let cache = std::sync::Arc::clone(&cache);
            std::thread::spawn(move || {
                let a = *cache.get_or_build("cached", || Ok::<_, ()>(9)).unwrap();
                let b = *cache.get_or_build("other", || Ok::<_, ()>(3)).unwrap();
                done_tx.send((a, b)).unwrap();
            });
        }
        assert_eq!(done.recv_timeout(Duration::from_secs(10)).unwrap(), (1, 3));
        release_tx.send(()).unwrap();
        assert_eq!(*slow.join().unwrap(), 2);
        assert_eq!(cache.len(), 3);
    }

    #[test]
    fn a_failed_build_is_not_kept() {
        let cache = BuildCache::<u32>::new();
        assert_eq!(cache.get_or_build("k", || Err("no")), Err("no"));
        assert_eq!(cache.len(), 0);
        assert_eq!(*cache.get_or_build("k", || Ok::<_, &str>(4)).unwrap(), 4);
        // Built once: a later build closure is never run.
        assert_eq!(*cache.get_or_build("k", || Ok::<_, &str>(5)).unwrap(), 4);
    }
}

#[cfg(test)]
mod catalog_context_tests {
    #[tokio::test(flavor = "multi_thread")]
    async fn context_task_keeps_call_owner_across_blocking_pool() {
        crate::test_support::ensure_crypto_provider();
        let tmp = tempfile::tempdir().unwrap();
        let root = rupu_runtime::managed_work::Context::activate(
            tmp.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        let admitted = root.begin("mcp_call", "call_fixture").unwrap();
        let context = admitted.context();
        let expected = context.parent_intent.clone();
        drop(admitted);
        let factory = Arc::new(factory(&root.global_dir));
        let build =
            rupu_runtime::managed_work::scope(Some(context), async { factory.context_task(None) })
                .await;
        let tool_context = tokio::task::spawn_blocking(build).await.unwrap().unwrap();
        let mut command = std::process::Command::new("unused-test-command");
        tool_context
            .services
            .subprocess_environment
            .apply(&mut command, "call_fixture")
            .unwrap();
        let value = command
            .get_envs()
            .find(|(key, _)| *key == rupu_runtime::managed_work::MANAGED_CONTEXT_ENV)
            .and_then(|(_, value)| value)
            .unwrap();
        let handed: rupu_runtime::managed_work::Context =
            serde_json::from_str(value.to_str().unwrap()).unwrap();
        assert_eq!(handed.parent_intent, expected);
    }

    use super::CliContextFactory;
    use rupu_mcp::ContextFactory;
    use rupu_workspace::{CustomerStore, NewCustomer, ProjectRef, WorkspaceStore};
    use std::path::Path;
    use std::sync::Arc;

    fn factory(global: &Path) -> CliContextFactory {
        let cfg = rupu_config::Config::default();
        CliContextFactory::new(
            global.to_path_buf(),
            &cfg,
            Arc::new(crate::accounts::resolver_for(&cfg)),
            Arc::new(rupu_scm::Registry::empty()),
        )
    }

    fn register(global: &Path, dir: &Path) -> rupu_workspace::Workspace {
        rupu_workspace::store::upsert(
            &WorkspaceStore {
                root: global.join("workspaces"),
            },
            dir,
        )
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn catalog_calls_refresh_global_and_project_only_enrollment_without_restart() {
        crate::test_support::ensure_crypto_provider();
        let global = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let workspace = register(global.path(), project.path());
        std::fs::write(
            global.path().join("config.toml"),
            "[scm.work]\nkind='github'\n",
        )
        .unwrap();
        std::fs::create_dir(project.path().join(".rupu")).unwrap();
        std::fs::write(
            project.path().join(".rupu/config.toml"),
            "[scm.project-work]\nkind='gitlab'\n",
        )
        .unwrap();
        let resolver =
            rupu_auth::KeychainResolver::at(global.path().join("auth.json")).without_environment();
        let source = Arc::new(crate::cp_scm::CurrentScm::new(
            global.path().into(),
            resolver.clone(),
        ));
        let factory = Arc::new(factory(global.path()).with_current_scm(source));
        // Advertisement stays stable; each call still resolves current services.
        let construct = Arc::clone(&factory);
        let catalog = tokio::task::spawn_blocking(move || rupu_mcp::CatalogSource::new(construct))
            .await
            .unwrap()
            .unwrap();
        let old_global = on_pool(&factory, None).await.unwrap().services.scm.unwrap();
        let old_project = on_pool(&factory, Some(&workspace.id))
            .await
            .unwrap()
            .services
            .scm
            .unwrap();
        assert!(old_global
            .accounts_for(rupu_scm::Platform::Github)
            .is_empty());
        assert!(old_project
            .accounts_for(rupu_scm::Platform::Gitlab)
            .is_empty());
        resolver
            .store_named(
                "work",
                rupu_providers::AuthMode::ApiKey,
                &rupu_auth::StoredCredential::api_key("global-enrollment-fixture"),
            )
            .await
            .unwrap();
        resolver
            .store_named(
                "project-work",
                rupu_providers::AuthMode::ApiKey,
                &rupu_auth::StoredCredential::api_key("project-enrollment-fixture"),
            )
            .await
            .unwrap();
        let global_next = on_pool(&factory, None).await.unwrap().services.scm.unwrap();
        let project_next = on_pool(&factory, Some(&workspace.id))
            .await
            .unwrap()
            .services
            .scm
            .unwrap();
        assert_eq!(
            global_next.accounts_for(rupu_scm::Platform::Github),
            vec![rupu_scm::AccountId::new("work")]
        );
        assert!(global_next
            .accounts_for(rupu_scm::Platform::Gitlab)
            .is_empty());
        assert_eq!(
            project_next.accounts_for(rupu_scm::Platform::Gitlab),
            vec![rupu_scm::AccountId::new("project-work")]
        );
        assert!(old_global
            .accounts_for(rupu_scm::Platform::Github)
            .is_empty());
        assert!(old_project
            .accounts_for(rupu_scm::Platform::Gitlab)
            .is_empty());
        resolver
            .forget_named("project-work", rupu_providers::AuthMode::ApiKey)
            .await
            .unwrap();
        assert!(on_pool(&factory, Some(&workspace.id))
            .await
            .unwrap()
            .services
            .scm
            .unwrap()
            .accounts_for(rupu_scm::Platform::Gitlab)
            .is_empty());
        std::fs::write(global.path().join("auth.json"), "invalid fixture auth").unwrap();
        assert!(on_pool(&factory, None)
            .await
            .unwrap()
            .services
            .scm
            .is_none());
        use rupu_mcp::ToolSource;
        assert!(catalog
            .tools()
            .iter()
            .any(|tool| tool.name == "scm.repos.list"));
        let result = catalog
            .call(
                "scm.repos.list",
                serde_json::json!({}),
                &rupu_mcp::CallCx::default(),
            )
            .await;
        assert!(
            matches!(result, Some(rupu_mcp::ToolResult::Error(message)) if message.contains("not available"))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_project_call_is_layered_with_its_customers_config() {
        crate::test_support::ensure_crypto_provider();
        let global = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let wa = register(global.path(), a.path());
        let wb = register(global.path(), b.path());
        let customers = CustomerStore::new(global.path());
        customers
            .create(
                "acme",
                &NewCustomer {
                    name: "Acme".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        std::fs::write(customers.config_path("acme"), "[bash]\ntimeout_secs = 7\n").unwrap();
        customers.assign("acme", ProjectRef::Id(&wa.id)).unwrap();

        let f = Arc::new(factory(global.path()));
        let ca = on_pool(&f, Some(&wa.id)).await.unwrap();
        assert_eq!(ca.services.customer.as_deref(), Some("acme"));
        assert_eq!(ca.workspace.bash.timeout_secs, 7);
        assert_eq!(ca.workspace.id, wa.id);
        // Another project, no customer: neither the slug nor the value.
        let cb = on_pool(&f, Some(&wb.id)).await.unwrap();
        assert_eq!(cb.services.customer, None);
        assert_ne!(cb.workspace.bash.timeout_secs, 7);
        // By path, the same project as by id; no workspace = the global layer.
        let by_path = on_pool(&f, Some(a.path().to_str().unwrap())).await.unwrap();
        assert_eq!(by_path.services.customer.as_deref(), Some("acme"));
        let none = on_pool(&f, None).await.unwrap();
        assert_eq!(none.services.customer, None);
        assert_eq!(f.projects.len(), 2, "one enrollment source per project");
    }

    /// `context` as `CatalogSource::call` runs it: on the blocking pool.
    async fn on_pool(
        f: &Arc<CliContextFactory>,
        ws: Option<&str>,
    ) -> Result<rupu_tools::ToolContext, String> {
        let (f, ws) = (Arc::clone(f), ws.map(str::to_string));
        tokio::task::spawn_blocking(move || f.context(ws.as_deref()))
            .await
            .unwrap()
    }

    /// Two projects' first contexts at once both complete (discovery runs
    /// on the blocking pool, blocking on the runtime), each its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_first_contexts_for_two_projects_both_complete() {
        crate::test_support::ensure_crypto_provider();
        let global = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let wa = register(global.path(), a.path());
        let wb = register(global.path(), b.path());
        let f = Arc::new(factory(global.path()));
        let (ca, cb) = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            futures_util::future::join(on_pool(&f, Some(&wa.id)), on_pool(&f, Some(&wb.id))),
        )
        .await
        .expect("both contexts complete");
        assert_eq!(ca.unwrap().workspace.id, wa.id);
        assert_eq!(cb.unwrap().workspace.id, wb.id);
        assert_eq!(f.projects.len(), 2);
    }

    #[tokio::test]
    async fn workspace_resolution_errors() {
        let global = tempfile::tempdir().unwrap();
        let existing = tempfile::tempdir().unwrap();
        let f = factory(global.path());
        let err = |ws: &str| f.context(Some(ws)).map(|_| ()).unwrap_err();
        assert_eq!(err("ws_nope"), "no registered project `ws_nope`");
        // Exists, but was never registered.
        let p = existing.path().to_str().unwrap();
        assert_eq!(err(p), format!("no registered project `{p}`"));
        // An absolute path that does not exist.
        let gone = existing.path().join("gone");
        let g = gone.to_str().unwrap();
        assert_eq!(err(g), format!("no registered project `{g}`"));
        // Relative: an unknown id, never resolved against the server's cwd.
        assert_eq!(err("."), "no registered project `.`");
        assert_eq!(err("a/b"), "no registered project `a/b`");
    }

    #[tokio::test]
    async fn an_unreadable_project_record_is_reported_not_swallowed() {
        let global = tempfile::tempdir().unwrap();
        let dir = global.path().join("workspaces");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ws_bad.toml"), "not = [valid").unwrap();
        let f = factory(global.path());
        let e = f.context(Some("ws_bad")).map(|_| ()).unwrap_err();
        assert!(
            e.contains("ws_bad") && !e.starts_with("no registered"),
            "{e}"
        );
    }
}

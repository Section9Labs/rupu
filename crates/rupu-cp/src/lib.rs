//! rupu-cp — control-plane HTTP server for the rupu web UI.
//!
//! `serve` is the main entrypoint; wire it from `rupu cp serve`.

pub mod admin_ops;
pub mod agent_launcher;
pub mod agentiflow_launcher;
pub mod api;
pub mod auth;
pub mod codename;
pub mod codename_legacy;
pub mod codename_palette;
pub mod config_write;
pub mod customers;
pub mod definition_generator;
pub mod embed;
pub mod error;
pub mod fleet_inventory;
pub mod forge_write_store;
pub mod forge_writer;
pub mod host;
pub mod issue_reader;
pub mod launcher;
pub mod managed_runtime;
pub mod mcp;
pub mod model_catalog;
pub mod net;
pub mod netflow_index;
pub mod netflow_prune;
pub mod node;
pub mod pagination;
pub mod path_guard;
pub mod query;
pub mod repos;
pub mod server;
pub mod session_commands;
pub mod session_mutator;
pub mod session_sender;
pub mod session_starter;
pub mod skill_installer;
pub mod sse;
pub mod state;
pub mod transcript_mutator;
pub mod transcript_tail;
pub mod usage;
/// The usage index moved to `rupu_orchestrator` (a run's usage is one
/// definition for the control plane and the CLI); re-exported at its old
/// path.
pub use rupu_orchestrator::usage_index;
pub mod usage_sources;

use anyhow::Context as _;
use rupu_config::PricingConfig;
use std::io::IsTerminal as _;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use tracing::info;

pub struct ServeOpts {
    pub bind: SocketAddr,
    /// If set, `/api/*` requires this token: a bearer header, or the browser
    /// cookie the printed `?token=` link sets (see [`auth`]).
    pub token: Option<String>,
    pub global_dir: PathBuf,
    /// Open the served URL in the default browser on startup (best-effort, and
    /// only when stdout is a terminal). Ordinary startup always prints the URL;
    /// managed native startup suppresses both printing and browser opening.
    pub open_browser: bool,
    /// Optional run-launcher adapter. rupu-cli's `cp serve` provides the
    /// subprocess-spawning impl; `None` disables launching from the web UI.
    pub launcher: Option<std::sync::Arc<dyn crate::launcher::RunLauncher>>,
    /// Optional session-sender adapter. rupu-cli's `cp serve` provides the
    /// subprocess-spawning impl; `None` disables sending to sessions from the
    /// web UI.
    pub session_sender: Option<std::sync::Arc<dyn crate::session_sender::SessionSender>>,
    /// Optional repo-lister adapter. rupu-cli's `cp serve` provides the
    /// registry-backed impl; `None` → `/api/repos` returns 501.
    pub repos: Option<std::sync::Arc<dyn crate::repos::RepoLister>>,
    /// Optional model-catalog adapter (discovered model limits + manual
    /// refetch). rupu-cli's `cp serve` provides the runtime-backed impl;
    /// `None` → `/api/models*` return 501.
    pub model_catalog: Option<std::sync::Arc<dyn crate::model_catalog::ModelCatalog>>,
    /// Optional agent-launcher adapter. rupu-cli's `cp serve` provides the
    /// subprocess-spawning impl; `None` disables agent launching from the web UI.
    pub agent_launcher: Option<std::sync::Arc<dyn crate::agent_launcher::AgentLauncher>>,
    /// Optional session-starter adapter. rupu-cli's `cp serve` provides the
    /// subprocess-spawning impl; `None` disables session starting from the web UI.
    pub session_starter: Option<std::sync::Arc<dyn crate::session_starter::SessionStarter>>,
    /// Optional definition-generator adapter. rupu-cli's `cp serve` provides the
    /// orchestrator-backed impl; `None` → the generate endpoints return 501.
    pub generator: Option<std::sync::Arc<dyn crate::definition_generator::DefinitionGenerator>>,
    /// Optional session-mutator adapter. rupu-cli's `cp serve` provides the
    /// subprocess impl; `None` → the session archive/restore/delete endpoints
    /// return 501.
    pub session_mutator: Option<std::sync::Arc<dyn crate::session_mutator::SessionMutator>>,
    /// Optional transcript-mutator adapter (standalone agent-run
    /// transcripts). rupu-cli's `cp serve` provides the subprocess impl;
    /// `None` → the transcript archive/delete endpoints return 501.
    pub transcript_mutator:
        Option<std::sync::Arc<dyn crate::transcript_mutator::TranscriptMutator>>,
    /// Optional fleet-inventory adapter (provider probes + SCM inventory).
    /// rupu-cli's `cp serve` provides it; `None` → the dashboard's fleet strip
    /// reports nothing for the provider- and SCM-backed counts rather than
    /// fabricating zeros.
    pub inventory: Option<std::sync::Arc<dyn crate::fleet_inventory::FleetInventory>>,
    /// Serve the embedded web UI. `false` (`--no-web`): `/api/*`, `/healthz`
    /// and `/mcp` only.
    pub web: bool,
    /// Serve `/mcp` over these options. `None` (`--no-mcp`): `/mcp` is a 404.
    pub mcp: Option<mcp::McpOpts>,
    /// Optional agentiflow-launcher adapter. rupu-cli's `cp serve` provides
    /// the detached-start impl; `None` → `POST /api/agentiflows` returns 501.
    pub agentiflow_launcher:
        Option<std::sync::Arc<dyn crate::agentiflow_launcher::AgentiflowLauncher>>,
    /// Optional skill-installer adapter (the git fetch behind
    /// `/api/skills/install|update`). rupu-cli's `cp serve` provides it;
    /// `None` → those endpoints return 501.
    pub skill_installer: Option<std::sync::Arc<crate::skill_installer::SkillInstaller>>,
    /// Optional cron-tick and autoflow-cycle adapter. rupu-cli's `cp serve`
    /// provides it; `None` → those two endpoints return 501.
    pub admin_ops: Option<std::sync::Arc<dyn crate::admin_ops::AdminOps>>,
}

/// The browser-clickable URL for a bound address. An unspecified bind host
/// (`0.0.0.0` / `::`) is rewritten to loopback so the printed link works.
fn click_url(addr: SocketAddr) -> String {
    let host = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
        IpAddr::V4(ip) => ip.to_string(),
    };
    format!("http://{host}:{}", addr.port())
}

/// Best-effort browser launch (macOS `open`, other Unix `xdg-open`). Never
/// fails the server — a missing opener or headless session is silently skipped.
fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let opener: Option<&str> = Some("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let opener: Option<&str> = Some("xdg-open");
    #[cfg(not(unix))]
    let opener: Option<&str> = None;
    if let Some(opener) = opener {
        let _ = std::process::Command::new(opener).arg(url).spawn();
    }
}

/// Load the user's `[pricing]` overrides from `<global_dir>/config.toml`.
///
/// Returns an empty `PricingConfig` when the file is absent, and falls back
/// to `default()` (with a warning) when it exists but cannot be read/parsed.
/// `rupu_config::pricing::lookup` falls back to the builtin price table, so
/// cost still resolves for common models even when this is empty.
fn load_pricing(global_dir: &Path) -> PricingConfig {
    let config_path = global_dir.join("config.toml");
    if !config_path.exists() {
        return PricingConfig::default();
    }
    match rupu_config::layer_files(rupu_config::LayerPaths::global_only(&config_path)) {
        Ok(cfg) => cfg.pricing,
        Err(e) => {
            tracing::warn!(path = %config_path.display(), error = %e, "failed to load [pricing]; using builtin prices only");
            PricingConfig::default()
        }
    }
}

/// Response header `/healthz` sets to the serving process's PID, so a
/// second `rupu cp serve` that loses the bind race can name the daemon
/// that still owns the port (see [`bind`]).
pub const HEALTHZ_PID_HEADER: &str = "x-rupu-pid";
/// Response header `/healthz` sets to the serving crate version.
pub const HEALTHZ_VERSION_HEADER: &str = "x-rupu-version";
/// Present only for a supervised native launch; binds live health to its receipt.
pub const HEALTHZ_LAUNCH_ID_HEADER: &str = "x-rupu-launch-id";

/// A live rupu control plane found answering on an address we failed to
/// bind. Both fields come from the [`HEALTHZ_PID_HEADER`] /
/// [`HEALTHZ_VERSION_HEADER`] response headers; a pre-header daemon still
/// answers `ok` and is reported without them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingServer {
    pub pid: Option<u32>,
    pub version: Option<String>,
}

impl std::fmt::Display for ExistingServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.pid, &self.version) {
            (Some(pid), Some(v)) => write!(f, "pid {pid}, rupu {v}"),
            (Some(pid), None) => write!(f, "pid {pid}"),
            (None, Some(v)) => write!(f, "rupu {v}, pid unknown"),
            (None, None) => write!(f, "pid unknown"),
        }
    }
}

/// How long [`bind`] waits for an occupant of a busy port to answer
/// `/healthz` before concluding it isn't a rupu control plane.
const EXISTING_SERVER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Probe `addr` for a live rupu control plane: `GET /healthz` must answer
/// `200 ok`. Anything else (connection refused, a different service, a
/// timeout) is `None`. Loopback-rewritten like [`click_url`], so an
/// unspecified bind (`0.0.0.0`) is probed on `127.0.0.1`.
pub async fn probe_existing_server(addr: SocketAddr) -> Option<ExistingServer> {
    let url = format!("{}/healthz", click_url(addr));
    // The daemon's own probe of a sibling daemon is not run-scoped traffic:
    // unrecorded, same as every other `cp serve` self-egress (`NullSink`).
    let client = rupu_netflow::http::client_with(
        rupu_netflow::FlowCtx::system(rupu_netflow::Origin::System),
        reqwest::Client::builder().timeout(EXISTING_SERVER_PROBE_TIMEOUT),
        std::sync::Arc::new(rupu_netflow::NullSink),
    )
    .ok()?;
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let pid = header(HEALTHZ_PID_HEADER).and_then(|s| s.parse().ok());
    let version = header(HEALTHZ_VERSION_HEADER);
    let body = resp.text().await.ok()?;
    (body.trim() == "ok").then_some(ExistingServer { pid, version })
}

/// Bind the control-plane listener, or explain exactly why not.
///
/// Split out of [`serve`] so `rupu cp serve` can take the address FIRST —
/// before it spawns any of its background loops — and fail fast, non-zero,
/// when the port is taken. Binding only after those loops were already
/// running meant a bind failure had to wait for every in-flight tick (an
/// SCM inventory refresh mid-GitHub-call, say) to drain before the error
/// was even printed: the process looked alive for minutes, held outbound
/// connections, and served nothing (observed 2026-09-04).
///
/// On `EADDRINUSE` the address is also probed for a live rupu control
/// plane ([`probe_existing_server`]); when one answers, the error names
/// its PID so an operator whose "restart" forgot to stop the old daemon
/// learns which process still owns the port instead of guessing.
pub async fn bind(addr: SocketAddr) -> anyhow::Result<tokio::net::TcpListener> {
    match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => Ok(listener),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if let Some(existing) = probe_existing_server(addr).await {
                anyhow::bail!(
                    "failed to bind to {addr}: a rupu control plane is already serving there \
                     ({existing}); stop it first or pass a different --bind"
                );
            }
            Err(anyhow::Error::new(e).context(format!("failed to bind to {addr}")))
        }
        Err(e) => Err(anyhow::Error::new(e).context(format!("failed to bind to {addr}"))),
    }
}

/// [`bind`] then [`serve_on`]. Callers that run work of their own between
/// the two (`rupu cp serve`'s background loops) should call them
/// separately so a bind failure never has to wait on that work.
pub async fn serve(opts: ServeOpts) -> anyhow::Result<()> {
    let listener = bind(opts.bind).await?;
    serve_on(listener, opts).await
}

/// Everything `serve_on` wires before the prewarm: the `AppState` with its
/// adapters and the fully-wired host registry.
pub fn build_state(opts: &ServeOpts) -> state::AppState {
    let pricing = load_pricing(&opts.global_dir);

    // Build the AppState with the default (read-only) registry first so that
    // `run_store` and `global_dir` are available for the fully-wired registry
    // we build next.
    let app_state = state::AppState::new(opts.global_dir.clone(), pricing.clone())
        .with_launcher(opts.launcher.clone())
        .with_session_sender(opts.session_sender.clone())
        .with_repos(opts.repos.clone())
        .with_model_catalog(opts.model_catalog.clone())
        .with_agent_launcher(opts.agent_launcher.clone())
        .with_session_starter(opts.session_starter.clone())
        .with_generator(opts.generator.clone())
        .with_session_mutator(opts.session_mutator.clone())
        .with_transcript_mutator(opts.transcript_mutator.clone())
        .with_agentiflow_launcher(opts.agentiflow_launcher.clone())
        .with_skill_installer(opts.skill_installer.clone())
        .with_bind(opts.bind.to_string())
        .with_token_set(opts.token.is_some())
        .with_admin_ops(opts.admin_ops.clone());

    // Replace the default read-only registry with a fully-wired one that
    // holds the real launcher / sender / starter adapters.
    let local = crate::host::local::LocalHostConnector::new(
        opts.launcher.clone(),
        opts.agent_launcher.clone(),
        opts.session_starter.clone(),
        opts.session_sender.clone(),
        std::sync::Arc::clone(&app_state.run_store),
        app_state.global_dir.clone(),
    )
    .with_pricing(pricing)
    .with_inventory(opts.inventory.clone());
    let store = rupu_workspace::HostStore {
        root: app_state.global_dir.join("hosts"),
    };
    let registry = crate::host::registry::HostRegistry::new(store, std::sync::Arc::new(local))
        .with_tunnel_deps(
            std::sync::Arc::clone(&app_state.node_registry),
            std::sync::Arc::clone(&app_state.node_mirror),
            std::sync::Arc::clone(&app_state.run_store),
            std::sync::Arc::clone(&app_state.customer_pricing),
        );
    app_state.with_hosts(std::sync::Arc::new(registry))
}

/// Fold spend and netflow ledgers into their indexes in the background, so
/// the first page that shows them doesn't pay for reading every file.
pub fn spawn_prewarm(app_state: &state::AppState) {
    // Fold spend into the usage index in the background, so the first page
    // that shows it doesn't pay for reading every transcript.
    {
        let global = app_state.global_dir.clone();
        let run_store = std::sync::Arc::clone(&app_state.run_store);
        tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            usage::prewarm(&global, &run_store);
            info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usage index warmed"
            );
        });
    }

    // Read every netflow ledger into the index in the background, so the
    // first Network page load does not pay for opening every file.
    {
        let global = app_state.global_dir.clone();
        let index = std::sync::Arc::clone(&app_state.netflow_index);
        let budget_mb = app_state
            .config
            .read()
            .map(|c| c.netflow.cp_index_budget_mb)
            .unwrap_or(crate::netflow_index::DEFAULT_BUDGET_MB);
        tokio::task::spawn_blocking(move || {
            index.set_budget_bytes(budget_mb.saturating_mul(1024 * 1024));
            let started = std::time::Instant::now();
            let files = crate::api::netflow::prewarm_netflow_index(&index, &global);
            let st = index.status();
            info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                files,
                flows = st.flows,
                tier1_bytes = st.tier1_bytes,
                tier2_bytes = st.tier2_bytes,
                "netflow index warmed"
            );
        });
    }
}

/// Serve the control plane on an already-bound listener (see [`bind`]).
/// `opts.bind` is informational here (`GET /api/config`'s `status.bind`);
/// the listener's own address is what gets printed and served.
/// The startup warning for `/mcp` served on a non-loopback address with no
/// token: anyone who can reach it has full operator access. Visibility
/// only; nothing is refused.
pub(crate) fn open_mcp_warning(
    serves_mcp: bool,
    addr: std::net::SocketAddr,
    has_token: bool,
) -> Option<String> {
    (serves_mcp && !has_token && !addr.ip().is_loopback()).then(|| {
        format!(
            "warning: /mcp is served on {addr} without --token; anyone who can reach this address has full operator access"
        )
    })
}

pub async fn serve_on(listener: tokio::net::TcpListener, opts: ServeOpts) -> anyhow::Result<()> {
    serve_on_with_presentation(listener, opts, None).await
}

/// A supervised native launch never prints access-bearing startup links and
/// never opens a browser. The CLI publishes its private readiness receipt.
pub async fn serve_on_managed(
    listener: tokio::net::TcpListener,
    mut opts: ServeOpts,
    launch_id: &str,
) -> anyhow::Result<()> {
    opts.open_browser = false;
    opts.bind = listener
        .local_addr()
        .context("read managed listener address")?;
    let launch_id = axum::http::HeaderValue::from_str(launch_id)
        .context("invalid managed launch identity header")?;
    serve_on_with_presentation(listener, opts, Some(launch_id)).await
}

async fn serve_on_with_presentation(
    listener: tokio::net::TcpListener,
    opts: ServeOpts,
    launch_id: Option<axum::http::HeaderValue>,
) -> anyhow::Result<()> {
    if !opts.web && opts.mcp.is_none() {
        anyhow::bail!("nothing to serve: --no-web and --no-mcp together");
    }
    let open_browser = opts.open_browser;
    let show_links = launch_id.is_none();
    let mut app_state = build_state(&opts);
    if let Some(value) = &launch_id {
        app_state.managed_runtime = Some(
            managed_runtime::ManagedProcessIdentity::from_launch_id(
                value.to_str().context("invalid managed launch identity")?,
            )
            .map_err(anyhow::Error::msg)?,
        );
        if let Some(context) = rupu_runtime::managed_work::Context::current()? {
            anyhow::ensure!(
                context.launch_id == value.to_str()?
                    && context.global_dir == app_state.global_dir.canonicalize()?,
                "managed producer scope does not match this control plane"
            );
            app_state.managed_work = Some(context);
            app_state.managed_shutdown = Some(tokio_util::sync::CancellationToken::new());
        }
    }
    spawn_prewarm(&app_state);

    let token = opts.token.clone();
    app_state.managed_mcp_catalog = opts
        .mcp
        .as_ref()
        .and_then(|mcp| mcp.catalog.as_ref())
        .map(|catalog| catalog.supports_managed_admission());
    let mcp = match &opts.mcp {
        Some(m) => Some(mcp::build_server(&app_state, m).context("building the MCP server")?),
        None => None,
    };
    let serves_mcp = mcp.is_some();
    let web = opts.web;
    let managed_shutdown = app_state.managed_shutdown.clone();
    let app = server::router_with(app_state, opts.token, server::RouterOpts { web, mcp });
    let app = if let Some(shutdown) = managed_shutdown.clone() {
        // End existing SSE/streaming response bodies when managed shutdown is
        // requested. Otherwise graceful HTTP shutdown could wait indefinitely
        // for the native client's still-open transcript subscription. Preserve
        // the self-stop acknowledgement itself so the client can distinguish
        // an accepted request from a transport failure.
        app.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let shutdown = shutdown.clone();
                async move {
                    use futures_util::StreamExt;
                    let acknowledge = request.uri().path() == "/api/managed-runtime/drain/stop";
                    let response = next.run(request).await;
                    if acknowledge {
                        return response;
                    }
                    let (parts, body) = response.into_parts();
                    let stream = body
                        .into_data_stream()
                        .take_until(shutdown.cancelled_owned());
                    axum::response::Response::from_parts(
                        parts,
                        axum::body::Body::from_stream(stream),
                    )
                }
            },
        ))
    } else {
        app
    };
    let app = if let Some(launch_id) = launch_id {
        app.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let launch_id = launch_id.clone();
                async move {
                    let is_health = request.uri().path() == "/healthz";
                    let mut response = next.run(request).await;
                    if is_health {
                        response
                            .headers_mut()
                            .insert(HEALTHZ_LAUNCH_ID_HEADER, launch_id);
                    }
                    response
                }
            },
        ))
    } else {
        app
    };

    let addr = listener.local_addr()?;
    // With a token, the printed (and opened) link carries it once: the first
    // page load trades it for the browser's token cookie and drops it from
    // the address bar (`auth::bootstrap_cookie`).
    let url = match &token {
        Some(t) => auth::bootstrap_url(&click_url(addr), t),
        None => click_url(addr),
    };
    // Always surface the URL prominently — independent of RUST_LOG / tracing.
    if show_links && web {
        println!("\n  ➜  rupu Control Plane  →  {url}");
    } else if show_links {
        println!(
            "\n  ➜  rupu Control Plane (API only, --no-web)  →  {}",
            click_url(addr)
        );
    }
    if show_links && serves_mcp {
        let mcp_url = format!("{}/mcp", click_url(addr));
        println!("  ➜  rupu MCP  →  {mcp_url}");
        match &token {
            Some(t) => println!(
                "     claude mcp add --transport http rupu {mcp_url} --header \"Authorization: Bearer {t}\""
            ),
            None => println!("     claude mcp add --transport http rupu {mcp_url}"),
        }
    }
    if show_links {
        println!();
    }
    if let Some(warning) = open_mcp_warning(serves_mcp, addr, token.is_some()) {
        eprintln!("{warning}");
        tracing::warn!("{warning}");
    }
    // The log gets the URL without the token: tracing sinks outlive the
    // terminal.
    info!("rupu cp serving on {}", click_url(addr));

    // Auto-open only when interactive (a real terminal), so headless / scripted
    // / supervised runs don't spawn a surprise browser. `--no-open` forces off.
    if web && open_browser && std::io::stdout().is_terminal() {
        open_in_browser(&url);
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            match managed_shutdown {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        })
        .await
        .context("control-plane server error")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_url_rewrites_unspecified_to_loopback() {
        let p = |s: &str| click_url(s.parse::<SocketAddr>().unwrap());
        assert_eq!(p("0.0.0.0:7878"), "http://127.0.0.1:7878");
        assert_eq!(p("127.0.0.1:7878"), "http://127.0.0.1:7878");
        assert_eq!(p("192.168.1.5:9000"), "http://192.168.1.5:9000");
        assert_eq!(p("[::]:7878"), "http://[::1]:7878");
    }

    #[test]
    fn open_mcp_warning_only_for_an_untokened_non_loopback_mcp() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let w = open_mcp_warning(true, a("0.0.0.0:7879"), false).expect("warns");
        assert_eq!(
            w,
            "warning: /mcp is served on 0.0.0.0:7879 without --token; anyone who can reach this address has full operator access"
        );
        assert!(open_mcp_warning(true, a("192.168.1.5:9000"), false).is_some());
        assert!(open_mcp_warning(true, a("[::]:9000"), false).is_some());
        // A token, a loopback bind, or no MCP: no warning.
        assert!(open_mcp_warning(true, a("0.0.0.0:7879"), true).is_none());
        assert!(open_mcp_warning(true, a("127.0.0.1:7879"), false).is_none());
        assert!(open_mcp_warning(true, a("[::1]:7879"), false).is_none());
        assert!(open_mcp_warning(false, a("0.0.0.0:7879"), false).is_none());
    }

    /// Regression for the 2026-09-04 linger: a bind failure must surface as
    /// an error naming the address, immediately, not after unrelated work.
    #[tokio::test]
    async fn bind_fails_fast_with_address_when_port_is_taken_by_a_stranger() {
        // A plain socket that never speaks HTTP: the probe must not
        // mistake it for a rupu control plane.
        let occupant = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = occupant.local_addr().unwrap();
        let started = std::time::Instant::now();
        let err = bind(addr).await.expect_err("second bind must fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!("failed to bind to {addr}")),
            "got: {msg}"
        );
        assert!(
            !msg.contains("already serving"),
            "stranger is not a rupu daemon: {msg}"
        );
        assert!(
            started.elapsed() < EXISTING_SERVER_PROBE_TIMEOUT * 2,
            "bind must not hang on a silent occupant"
        );
    }

    #[tokio::test]
    async fn bind_names_the_existing_control_plane_pid() {
        let dir = std::env::temp_dir().join(format!("rupu-cp-bind-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = state::AppState::new(dir.clone(), PricingConfig::default());
        let app = server::router(state, None);
        let occupant = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = occupant.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(occupant, app).await.unwrap();
        });

        let found = probe_existing_server(addr)
            .await
            .expect("healthz must answer");
        assert_eq!(found.pid, Some(std::process::id()));
        assert_eq!(found.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));

        let err = bind(addr).await.expect_err("second bind must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains(&addr.to_string()), "got: {msg}");
        assert!(msg.contains("already serving"), "got: {msg}");
        assert!(
            msg.contains(&format!("pid {}", std::process::id())),
            "got: {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_server_display_degrades_without_headers() {
        let full = ExistingServer {
            pid: Some(42),
            version: Some("0.1.0".into()),
        };
        assert_eq!(full.to_string(), "pid 42, rupu 0.1.0");
        let bare = ExistingServer {
            pid: None,
            version: None,
        };
        assert_eq!(bare.to_string(), "pid unknown");
    }

    #[test]
    fn load_pricing_empty_when_no_config_file() {
        let dir = std::env::temp_dir().join(format!("rupu-cp-pricing-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pricing = load_pricing(&dir);
        assert!(pricing.models.is_empty());
        assert!(pricing.agents.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_pricing_reads_user_overrides() {
        let dir = std::env::temp_dir().join(format!("rupu-cp-pricing-some-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "[pricing.anthropic.\"claude-sonnet-4-6\"]\ninput_per_mtok = 99.0\noutput_per_mtok = 99.0\n",
        )
        .unwrap();
        let pricing = load_pricing(&dir);
        let p = rupu_config::pricing::lookup(&pricing, "anthropic", "claude-sonnet-4-6", "any")
            .unwrap();
        assert_eq!(p.input_per_mtok, 99.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_pricing_falls_back_on_malformed_config() {
        let dir = std::env::temp_dir().join(format!("rupu-cp-pricing-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "this is not = valid = toml = [[[").unwrap();
        let pricing = load_pricing(&dir);
        assert!(pricing.models.is_empty());
        let p = rupu_config::pricing::lookup(&pricing, "anthropic", "claude-sonnet-4-6", "any")
            .unwrap();
        assert_eq!(p.input_per_mtok, 3.0); // builtin
        let _ = std::fs::remove_dir_all(&dir);
    }
}

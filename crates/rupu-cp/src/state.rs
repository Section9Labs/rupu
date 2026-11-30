use rupu_orchestrator::runs::RunStore;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

#[derive(Clone)]
pub struct AppState {
    /// Managed CP process identity only. No run, worker or session ownership
    /// follows from this value; it grants no drain or shutdown authority.
    pub(crate) managed_runtime: Option<crate::managed_runtime::ManagedProcessIdentity>,
    /// None means no catalog installed; custom sources must opt into admission.
    pub(crate) managed_mcp_catalog: Option<bool>,
    /// Explicitly bootstrapped local producer scope. A process identity alone
    /// never creates this authority, and remote hosts never inherit it.
    pub(crate) managed_work: Option<rupu_runtime::managed_work::Context>,
    /// Process-local graceful shutdown authority, installed only by the
    /// authenticated managed bootstrap. Never a saved PID or remote signal.
    pub(crate) managed_shutdown: Option<tokio_util::sync::CancellationToken>,
    #[cfg(unix)]
    pub(crate) managed_drain_scan: Arc<crate::api::managed_drain_scan::Cache>,
    #[cfg(unix)]
    pub workflow_observations: Arc<crate::api::workflow_observation::Cache>,
    pub review_pages: Arc<crate::api::review_pages::Cache>,
    /// Bounded immutable, read-time Agentiflow observations.
    pub agentiflow_observations: Arc<crate::api::agentiflows::observation::ObservationCache>,
    #[cfg(unix)]
    pub agentiflow_usage_pages: Arc<crate::api::agentiflows::usage_pages::UsageCache>,
    pub global_dir: PathBuf,
    /// Workspace dir — used for coverage data that lives under
    /// `<workspace>/.rupu/coverage/`. Defaults to `std::env::current_dir()`
    /// at construction time (Phase-1: single-project scope).
    pub workspace_dir: PathBuf,
    pub run_store: Arc<RunStore>,
    pub pricing: rupu_config::PricingConfig,
    /// Pricing per customer (global + that customer's layer), cached per slug
    /// and re-validated by the config files' mtimes — what customer rollups
    /// price a run with (plan ruling 9).
    pub customer_pricing: Arc<crate::customers::CustomerPricing>,
    /// The resolved global config snapshot, reloaded after a config write so
    /// newly-started runs see updated values. Read via `config.read()`.
    pub config: Arc<RwLock<rupu_config::Config>>,
    /// The global config as it was when this process started: what the
    /// start-time-only settings (`rupu cp serve`'s background loops) still
    /// run with. `PUT /api/config/global` compares against it to say which
    /// saved changes need a restart.
    pub boot_config: Arc<rupu_config::Config>,
    /// Optional run-launcher port. Defaults to `None`; rupu-cli's `cp serve`
    /// installs a subprocess-spawning adapter via [`AppState::with_launcher`].
    pub launcher: Option<Arc<dyn crate::launcher::RunLauncher>>,
    /// Optional session-sender port. Defaults to `None`; rupu-cli's `cp serve`
    /// installs a subprocess-spawning adapter via
    /// [`AppState::with_session_sender`].
    pub session_sender: Option<Arc<dyn crate::session_sender::SessionSender>>,
    /// Optional repo-lister port. Defaults to `None`; rupu-cli's `cp serve`
    /// installs the registry-backed adapter via [`AppState::with_repos`].
    pub repos: Option<Arc<dyn crate::repos::RepoLister>>,
    /// Optional model-catalog port (discovered model limits + manual
    /// refetch). Defaults to `None`; rupu-cli's `cp serve` installs the
    /// runtime-backed adapter via [`AppState::with_model_catalog`].
    pub model_catalog: Option<Arc<dyn crate::model_catalog::ModelCatalog>>,
    /// Optional agent-launcher port. Defaults to `None`; rupu-cli's `cp serve`
    /// installs a subprocess-spawning adapter via [`AppState::with_agent_launcher`].
    pub agent_launcher: Option<Arc<dyn crate::agent_launcher::AgentLauncher>>,
    /// Optional session-starter port. Defaults to `None`; rupu-cli's `cp serve`
    /// installs a subprocess-spawning adapter via [`AppState::with_session_starter`].
    pub session_starter: Option<Arc<dyn crate::session_starter::SessionStarter>>,
    /// Optional definition generator; `rupu cp serve` installs the
    /// orchestrator-backed adapter via [`AppState::with_generator`].
    pub generator: Option<Arc<dyn crate::definition_generator::DefinitionGenerator>>,
    /// Optional session-mutator port. Defaults to `None`; rupu-cli's `cp serve`
    /// installs a subprocess adapter via [`AppState::with_session_mutator`].
    pub session_mutator: Option<Arc<dyn crate::session_mutator::SessionMutator>>,
    /// Optional transcript-mutator port (standalone agent-run transcripts).
    /// Defaults to `None`; rupu-cli's `cp serve` installs a subprocess
    /// adapter via [`AppState::with_transcript_mutator`].
    pub transcript_mutator: Option<Arc<dyn crate::transcript_mutator::TranscriptMutator>>,
    /// Host registry. Defaults to a local-only registry (no launchers) so that
    /// read-only `rupu cp` works without a running daemon. `cp serve` replaces
    /// this with a fully-wired registry via [`AppState::with_hosts`].
    pub hosts: Arc<crate::host::registry::HostRegistry>,
    /// Per-run memoization for [`crate::api::run_resolve::resolve_run_location`]
    /// — see that function's doc comment for the TTL rationale. Keyed by
    /// `run_id`; value is `(resolved_at, location)`. Shared (not per-request)
    /// so repeated resolving-endpoint calls within one RunDetail page load
    /// reuse the first resolution instead of re-walking every store (and,
    /// worst case, re-probing every registered host) up to 4x.
    pub run_location_cache:
        Arc<Mutex<HashMap<String, (Instant, crate::api::run_resolve::RunLocation)>>>,
    /// Live tunnel connection registry. Shared across all WS handler tasks.
    pub node_registry: Arc<crate::node::NodeRegistry>,
    /// Mirror writer: streams artifact frames from tunnel nodes into the
    /// central [`RunStore`] so node runs appear as first-class runs.
    pub node_mirror: Arc<crate::node::NodeMirror>,
    /// The `--bind` address `rupu cp serve` was started with, as a display
    /// string (e.g. `127.0.0.1:7878`). Surfaced read-only via
    /// `GET /api/config`'s `status.bind` so the settings UI can show it next
    /// to the `restart_required` keys that change requires a restart to
    /// apply. Defaults to the CLI's documented default bind for tests / a
    /// bare `AppState::new`.
    pub bind: String,
    /// Whether `rupu cp serve` was started with a bearer token configured.
    /// A bool ONLY — the token value itself is never stored on `AppState`
    /// (the bearer-check middleware in `server::router` closes over the raw
    /// token directly), so it can never be echoed back through the config
    /// API.
    pub token_set: bool,
    /// Process-wide cache of the parsed ASN table (Fix 5, netflow Plan 3
    /// review round 3) — see [`crate::api::netflow::AsnCache`]'s doc comment
    /// for why every netflow-read handler goes through this instead of
    /// re-reading and re-parsing the multi-megabyte table file on every
    /// request.
    pub asn_cache: Arc<crate::api::netflow::AsnCache>,
    /// Process-wide memoization of the global-scope netflow attribution
    /// index — see [`crate::api::netflow::RunMetaCache`]'s doc comment
    /// for the fingerprint keying and the unaccounted-ledger-id honesty
    /// contract that lets it skip re-walking every run store on every
    /// `/api/netflow` + `/api/netflow/explorer` request.
    pub run_meta_cache: Arc<crate::api::netflow::RunMetaCache>,
    /// The shared, stat-validated netflow ledger index every local ledger
    /// read goes through (see [`crate::netflow_index`]); its memory budget
    /// is applied per request from `[netflow].cp_index_budget_mb`.
    pub netflow_index: Arc<crate::netflow_index::NetflowIndex>,
    /// Each remote host's last health probe, so `GET /api/hosts` (polled by
    /// the shell from every page) answers without waiting on SSH — see
    /// [`crate::host::probe_cache`].
    pub host_probes: Arc<crate::host::probe_cache::HostProbeCache<crate::api::hosts::RemoteProbe>>,
    /// Optional agentiflow-launcher port (`POST /api/agentiflows`). Defaults
    /// to `None`; rupu-cli's `cp serve` installs its detached-start adapter
    /// via [`AppState::with_agentiflow_launcher`].
    pub agentiflow_launcher: Option<Arc<dyn crate::agentiflow_launcher::AgentiflowLauncher>>,
    /// Optional skill-installer port (the git fetch behind
    /// `/api/skills/install|update`). Defaults to `None`; rupu-cli's `cp
    /// serve` installs `GitFetcher` via [`AppState::with_skill_installer`].
    pub skill_installer: Option<Arc<crate::skill_installer::SkillInstaller>>,
    /// The cron-tick and autoflow-cycle port (rupu-cli's `cp serve`
    /// provides it). `None` → `POST /api/cron/tick` and
    /// `POST /api/autoflows/:name/run` return 501.
    pub admin_ops: Option<Arc<dyn crate::admin_ops::AdminOps>>,
}

impl AppState {
    /// Installed work producers that cannot attest to durable managed
    /// admission. Optional absent ports cannot launch work and are omitted;
    /// the writable workflow launcher is required for a drain-ready runtime.
    pub(crate) fn uncovered_managed_producers(&self) -> Vec<&'static str> {
        let mut uncovered = Vec::new();
        match &self.launcher {
            None => uncovered.push("writable_launch_runtime"),
            Some(port) if !port.supports_managed_admission() => uncovered.push("workflow_launcher"),
            Some(_) => (),
        }
        if self
            .session_sender
            .as_ref()
            .is_some_and(|p| !p.supports_managed_admission())
        {
            uncovered.push("session_sender");
        }
        if self
            .session_starter
            .as_ref()
            .is_some_and(|p| !p.supports_managed_admission())
        {
            uncovered.push("session_starter");
        }
        if self
            .agent_launcher
            .as_ref()
            .is_some_and(|p| !p.independently_admits_managed_execution())
        {
            uncovered.push("agent_launcher");
        }
        if self
            .agentiflow_launcher
            .as_ref()
            .is_some_and(|p| !p.supports_managed_admission())
        {
            uncovered.push("agentiflow_launcher");
        }
        if self
            .generator
            .as_ref()
            .is_some_and(|p| !p.supports_managed_admission())
        {
            uncovered.push("definition_generator");
        }
        if self
            .session_mutator
            .as_ref()
            .is_some_and(|p| !p.supports_managed_admission())
        {
            uncovered.push("session_compaction");
        }
        if self
            .admin_ops
            .as_ref()
            .is_some_and(|p| !p.supports_managed_admission())
        {
            uncovered.push("automation_producers");
        }
        if self.managed_mcp_catalog == Some(false) {
            uncovered.push("mcp_catalog");
        }
        // TranscriptMutator only archives/deletes already-recorded artifacts.
        // Metadata/configuration ports likewise create no inference work.
        uncovered
    }

    pub fn new(global_dir: PathBuf, pricing: rupu_config::PricingConfig) -> Self {
        let run_store = Arc::new(RunStore::new(global_dir.join("runs")));
        let workspace_dir = std::env::current_dir().unwrap_or_else(|_| global_dir.clone());

        // Build tunnel deps first so they can be wired into the host registry.
        let node_registry = Arc::new(crate::node::NodeRegistry::new());
        let node_mirror = Arc::new(crate::node::NodeMirror::new(Arc::clone(&run_store)));

        // Build a read-only local-only registry. All launchers are `None` so
        // write-path operations return `HostConnectorError::Invalid`; list/get
        // run queries work fine because they only need `run_store`.
        let local = crate::host::local::LocalHostConnector::new(
            None,
            None,
            None,
            None,
            Arc::clone(&run_store),
            global_dir.clone(),
        )
        .with_pricing(pricing.clone());
        let store = rupu_workspace::HostStore {
            root: global_dir.join("hosts"),
        };
        let customer_pricing = Arc::new(crate::customers::CustomerPricing::new(
            global_dir.clone(),
            pricing.clone(),
        ));
        let hosts = Arc::new(
            crate::host::registry::HostRegistry::new(store, Arc::new(local)).with_tunnel_deps(
                Arc::clone(&node_registry),
                Arc::clone(&node_mirror),
                Arc::clone(&run_store),
                Arc::clone(&customer_pricing),
            ),
        );

        let boot = Self::resolve_global_config(&global_dir);
        let boot_config = Arc::new(boot.clone());
        let config = Arc::new(RwLock::new(boot));

        Self {
            managed_runtime: None,
            managed_mcp_catalog: None,
            managed_work: None,
            managed_shutdown: None,
            #[cfg(unix)]
            managed_drain_scan: Arc::new(Default::default()),
            global_dir,
            workspace_dir,
            run_store,
            pricing,
            customer_pricing,
            config,
            boot_config,
            launcher: None,
            session_sender: None,
            repos: None,
            review_pages: Arc::default(),
            model_catalog: None,
            agent_launcher: None,
            session_starter: None,
            generator: None,
            session_mutator: None,
            transcript_mutator: None,
            hosts,
            run_location_cache: Arc::new(Mutex::new(HashMap::new())),
            node_registry,
            node_mirror,
            bind: "127.0.0.1:7878".to_string(),
            token_set: false,
            asn_cache: Arc::new(crate::api::netflow::AsnCache::default()),
            run_meta_cache: Arc::new(crate::api::netflow::RunMetaCache::default()),
            netflow_index: Arc::new(crate::netflow_index::NetflowIndex::new(
                crate::netflow_index::DEFAULT_BUDGET_MB * 1024 * 1024,
            )),
            host_probes: Arc::default(),
            agentiflow_launcher: None,
            skill_installer: None,
            admin_ops: None,
            agentiflow_observations: Arc::default(),
            #[cfg(unix)]
            workflow_observations: Arc::default(),
            #[cfg(unix)]
            agentiflow_usage_pages: Arc::default(),
        }
    }

    /// Install a run-launcher adapter (or clear it with `None`).
    pub fn with_launcher(
        mut self,
        launcher: Option<Arc<dyn crate::launcher::RunLauncher>>,
    ) -> Self {
        self.launcher = launcher;
        self
    }

    /// Install a session-sender adapter (or clear it with `None`).
    pub fn with_session_sender(
        mut self,
        sender: Option<Arc<dyn crate::session_sender::SessionSender>>,
    ) -> Self {
        self.session_sender = sender;
        self
    }

    /// Install a repo-lister adapter (or clear it with `None`).
    pub fn with_repos(mut self, repos: Option<Arc<dyn crate::repos::RepoLister>>) -> Self {
        self.repos = repos;
        self
    }

    /// Install a model-catalog adapter (or clear it with `None`).
    pub fn with_model_catalog(
        mut self,
        catalog: Option<Arc<dyn crate::model_catalog::ModelCatalog>>,
    ) -> Self {
        self.model_catalog = catalog;
        self
    }

    /// Install an agent-launcher adapter (or clear it with `None`).
    pub fn with_agent_launcher(
        mut self,
        launcher: Option<Arc<dyn crate::agent_launcher::AgentLauncher>>,
    ) -> Self {
        self.agent_launcher = launcher;
        self
    }

    /// Install a session-starter adapter (or clear it with `None`).
    pub fn with_session_starter(
        mut self,
        starter: Option<Arc<dyn crate::session_starter::SessionStarter>>,
    ) -> Self {
        self.session_starter = starter;
        self
    }

    /// Install a definition-generator adapter (or clear it with `None`).
    pub fn with_generator(
        mut self,
        generator: Option<Arc<dyn crate::definition_generator::DefinitionGenerator>>,
    ) -> Self {
        self.generator = generator;
        self
    }

    /// Install a session-mutator adapter (or clear it with `None`).
    pub fn with_session_mutator(
        mut self,
        m: Option<Arc<dyn crate::session_mutator::SessionMutator>>,
    ) -> Self {
        self.session_mutator = m;
        self
    }

    /// Install a transcript-mutator adapter (or clear it with `None`).
    pub fn with_transcript_mutator(
        mut self,
        m: Option<Arc<dyn crate::transcript_mutator::TranscriptMutator>>,
    ) -> Self {
        self.transcript_mutator = m;
        self
    }

    /// Install an agentiflow-launcher adapter (or clear it with `None`).
    pub fn with_agentiflow_launcher(
        mut self,
        launcher: Option<Arc<dyn crate::agentiflow_launcher::AgentiflowLauncher>>,
    ) -> Self {
        self.agentiflow_launcher = launcher;
        self
    }

    /// Install a skill-installer adapter (or clear it with `None`).
    pub fn with_skill_installer(
        mut self,
        installer: Option<Arc<crate::skill_installer::SkillInstaller>>,
    ) -> Self {
        self.skill_installer = installer;
        self
    }

    /// Replace the host registry. Used by `cp serve` to install a fully-wired
    /// registry (with real launchers) after the default read-only one built in
    /// [`AppState::new`].
    pub fn with_hosts(mut self, hosts: Arc<crate::host::registry::HostRegistry>) -> Self {
        self.hosts = hosts;
        self
    }

    /// Override the workspace dir. Useful in tests and when the CP is
    /// launched with an explicit `--workspace` argument.
    pub fn with_workspace_dir(mut self, p: PathBuf) -> Self {
        self.workspace_dir = p;
        self
    }

    /// Record the bind address `rupu cp serve` was started with, as a
    /// display string. Purely informational (`GET /api/config`'s
    /// `status.bind`) — changing it here does not rebind the listener.
    pub fn with_bind(mut self, bind: String) -> Self {
        self.bind = bind;
        self
    }

    /// Record whether a bearer token was configured at `cp serve` startup.
    /// The token value itself is never threaded through `AppState`.
    pub fn with_token_set(mut self, token_set: bool) -> Self {
        self.token_set = token_set;
        self
    }

    /// Install the autoflow / cron / maintenance adapter (or clear it).
    pub fn with_admin_ops(mut self, ops: Option<Arc<dyn crate::admin_ops::AdminOps>>) -> Self {
        self.admin_ops = ops;
        self
    }

    /// Resolve the global config from `<global_dir>/config.toml` (no project
    /// layer — the CP is a global-scope process). Falls back to
    /// `Config::default()` if the file is absent, unparseable, or invalid, so
    /// a broken config never blocks CP startup — it just serves defaults
    /// until fixed.
    pub(crate) fn resolve_global_config(global_dir: &std::path::Path) -> rupu_config::Config {
        let path = global_dir.join("config.toml");
        match rupu_config::resolve(rupu_config::LayerPaths::global_only(&path)) {
            Ok(r) => r.config,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "failed to resolve global config; using defaults");
                rupu_config::Config::default()
            }
        }
    }

    /// Re-resolve the global config from disk and swap it into the snapshot.
    /// Called after a successful global-config write so already-running
    /// handlers (and newly-started runs) observe the update without a
    /// process restart.
    pub fn reload_config(&self) {
        let resolved = Self::resolve_global_config(&self.global_dir);
        if let Ok(mut w) = self.config.write() {
            *w = resolved;
        }
    }
}

#[cfg(test)]
mod managed_producer_contract_tests {
    use super::*;
    use crate::{
        launcher::{LaunchError, LaunchRequest, RunLauncher},
        session_sender::{SendError, SendMessageRequest, SessionSender},
    };

    struct LegacyLauncher;
    #[async_trait::async_trait]
    impl RunLauncher for LegacyLauncher {
        async fn launch(&self, _: LaunchRequest) -> Result<String, LaunchError> {
            unreachable!("contract test never starts work")
        }
    }
    struct AdmittingLauncher;
    #[async_trait::async_trait]
    impl RunLauncher for AdmittingLauncher {
        fn supports_managed_admission(&self) -> bool {
            true
        }
        async fn launch(&self, _: LaunchRequest) -> Result<String, LaunchError> {
            unreachable!("contract test never starts work")
        }
    }
    struct LegacySender;
    #[async_trait::async_trait]
    impl SessionSender for LegacySender {
        async fn send(&self, _: SendMessageRequest) -> Result<String, SendError> {
            unreachable!("contract test never starts work")
        }
    }

    #[test]
    fn presence_of_a_writable_adapter_does_not_prove_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = AppState::new(tmp.path().to_owned(), Default::default());
        assert_eq!(
            state.uncovered_managed_producers(),
            ["writable_launch_runtime"]
        );
        state.launcher = Some(Arc::new(LegacyLauncher));
        assert_eq!(state.uncovered_managed_producers(), ["workflow_launcher"]);
        state.launcher = Some(Arc::new(AdmittingLauncher));
        assert!(state.uncovered_managed_producers().is_empty());
    }

    #[test]
    fn custom_mcp_catalog_requires_its_own_admission_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = AppState::new(tmp.path().to_owned(), Default::default());
        state.launcher = Some(Arc::new(AdmittingLauncher));
        state.managed_mcp_catalog = Some(false);
        assert_eq!(state.uncovered_managed_producers(), ["mcp_catalog"]);
        state.managed_mcp_catalog = Some(true);
        assert!(state.uncovered_managed_producers().is_empty());
    }

    #[test]
    fn installed_legacy_optional_producer_blocks_but_absent_port_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = AppState::new(tmp.path().to_owned(), Default::default());
        state.launcher = Some(Arc::new(AdmittingLauncher));
        state.session_sender = Some(Arc::new(LegacySender));
        assert_eq!(state.uncovered_managed_producers(), ["session_sender"]);
        state.session_sender = None;
        assert!(state.uncovered_managed_producers().is_empty());
    }
}

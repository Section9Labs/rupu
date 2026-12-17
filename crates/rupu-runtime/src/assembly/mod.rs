//! The run assembler (spec 2026-10-07 W3, P5/P6, D13/D14).
//!
//! A launch site says *what* it wants — an [`Origin`], an identity, a prompt,
//! a workspace ([`LaunchSpec`]). [`RunAssembler`] derives everything else
//! once: provider and its config, model limits, recovery, permission, the
//! tool grant over the services the run provides, findings options, netflow,
//! `[bash]`, the usage ledger, and the frontmatter pins. [`run_agent`] is the
//! one way a production run starts: assemble → admission → the agent loop.
//!
//! Adding a launch site = adding an [`Origin`] variant and its row in
//! [`defaults_for`]. Building `AgentRunOpts` by hand outside this module is
//! refused by the `no_hand_built_run_opts` test.

mod messaging;
mod origin;
mod pins;
mod spec;

pub use messaging::{MessagingGrant, OffReason};
pub use origin::{
    defaults_for, CoverageStream, NetflowStreamRoot, Origin, OriginDefaults, ParentRun, UnitKey,
    UsageRoot,
};
pub use pins::PinRule;
pub use spec::{LaunchServices, LaunchSpec, Overrides, WorkspaceBinding};

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use rupu_agent::{AgentRunOpts, Hooks, OnUsageCallback, RunExit};
use rupu_tools::{
    BashConfig, GrantError, LaunchPool, LaunchScope, ParentLink, PermissionMode, PermissionPolicy,
    RunIdentity, ToolContext, ToolServices, WorkspaceScope,
};

use crate::hop_builder::{recovery_opts, AgentOverrides};
use crate::model_limits::LimitsContext;
use crate::provider_factory::{
    self, AgentProviderSettings, FactoryError, OpenAiCompatibleParams, ProviderConfig,
};
use crate::usage_ledger::UsageLedger;

/// What a [`RunAssembler`] is built from: the config a process (or one root
/// run) runs under and the resources its runs share.
pub struct AssemblyContext {
    /// `RUPU_HOME`.
    pub global: PathBuf,
    /// The project the runs belong to (its `.rupu/agents`, its netflow
    /// directory).
    pub project_root: Option<PathBuf>,
    /// The layered config (global → customer → project).
    pub config: rupu_config::Config,
    /// The customer the config was layered with; recorded on every run.
    pub customer: Option<String>,
    pub resolver: Arc<rupu_auth::KeychainResolver>,
    /// The SCM/issue registry the root's runs share. `None` = no connector
    /// tools.
    pub scm: Option<Arc<rupu_scm::Registry>>,
    /// The `[findings]` base options plus the root's engagement; each run
    /// resolves its own profile on top.
    pub findings: rupu_coverage::FindingWriteOptions,
    /// The process-wide subprocess-capture backend.
    pub net_capture: Option<Arc<dyn rupu_netflow::SubprocessCapture>>,
    /// The agents and workflows the runs can draw on (`agents.*`,
    /// `workflows.list` / `workflows.get`, `catalog.search`): the site's
    /// `rupu_orchestrator::FsCatalog`. `None` = no `Service::Catalog`, so an
    /// agent naming a roster tool gets a `tool_unavailable` notice.
    pub catalog: Option<Arc<dyn rupu_tools::CatalogPort>>,
}

impl AssemblyContext {
    /// A context over the `RUPU_HOME` at `global` with the default config,
    /// its auth file, no SCM registry, no customer and the default findings
    /// options — a test's, or a site's starting point before it fills in
    /// what it has.
    pub fn minimal(global: PathBuf) -> Self {
        Self {
            resolver: Arc::new(rupu_auth::KeychainResolver::for_home(&global)),
            global,
            project_root: None,
            config: rupu_config::Config::default(),
            customer: None,
            scm: None,
            findings: rupu_coverage::FindingWriteOptions::default(),
            net_capture: None,
            catalog: None,
        }
    }
}

/// Why a run could not be assembled.
#[derive(Debug, thiserror::Error)]
pub enum AssembleError {
    /// The agent file is missing or does not parse. Raised by the site that
    /// loads it (a workflow step's factory), before there is a spec to
    /// assemble.
    #[error("agent `{agent}` not found or failed to load: {message}")]
    AgentLoad { agent: String, message: String },
    #[error(
        "provider '{0}' is not a built-in provider, is not a declared account (no \
         [providers.{0}] with a vendor `kind` — declare one with `rupu auth login --account {0} \
         --kind <vendor>`), and is not declared as [providers.{0}] with kind = \
         \"openai-compatible\" and a base_url in config.toml"
    )]
    UnknownProvider(String),
    #[error("build provider {provider} ({model}): {source}")]
    ProviderBuild {
        provider: String,
        model: String,
        #[source]
        source: FactoryError,
    },
    /// A headless harness or delegated child cannot obtain required approval.
    #[error("ask permission mode requires an approval channel; this headless session or child has none (select readonly, or explicitly authorize bypass)")]
    ApprovalUnavailable,
    #[error("cannot read workflow approval policy: {0}")]
    ApprovalPolicy(#[source] std::io::Error),
    #[error("managed runtime admission: {0}")]
    ManagedAdmission(#[source] std::io::Error),
    #[error("tool grant: {0}")]
    Grant(#[from] GrantError),
    /// The run's skills (the agent's and the launch's) don't resolve, or
    /// the skills directories can't be read. Typed, so an fd-exhaustion
    /// behind it stays classifiable. `looked_in` is the layers searched, so
    /// an unknown skill's message names where to install it.
    #[error("skills: {source}{}", source.install_hint(looked_in))]
    Skills {
        source: rupu_agent::SkillCheckError,
        looked_in: rupu_skills::LayerDirs,
    },
}

impl rupu_agent::fd_budget::FdExhaustion for AssembleError {
    fn is_fd_exhaustion(&self) -> bool {
        match self {
            AssembleError::Skills { source, .. } => source.is_fd_exhaustion(),
            _ => false,
        }
    }
}

impl AssembleError {
    /// The run failure this assembly error is, for a site that records it
    /// the way it records a failed run (`rupu run`'s `run.json`, a session
    /// turn).
    pub fn into_run_error(self) -> rupu_agent::RunError {
        match self {
            AssembleError::Grant(e) => rupu_agent::RunError::ToolGrant(e.to_string()),
            AssembleError::Skills { .. }
            | AssembleError::ApprovalUnavailable
            | AssembleError::ApprovalPolicy(_)
            | AssembleError::ManagedAdmission(_) => {
                rupu_agent::RunError::Preflight(self.to_string())
            }
            other => rupu_agent::RunError::Provider(other.to_string()),
        }
    }

    /// Record the run this error stopped as a failed run, and return its
    /// failure (W3 §3.6 — what the workflow step's error-stub providers used
    /// to produce by failing the run's first call). A failed grant already
    /// left its empty transcript ([`RunAssembler::assemble`]); everything
    /// else writes the unstarted run's transcript
    /// ([`rupu_agent::record_unstarted_run`]):
    ///
    /// - a missing agent, verbatim, with where it was looked for;
    /// - an undeclared provider, or skills that don't resolve, as its
    ///   config error;
    /// - a provider that did not build, as the auth error a first call on
    ///   it raised, with the `rupu auth login` hint.
    pub fn record_unstarted(self, run: rupu_agent::UnstartedRun<'_>) -> rupu_agent::RunError {
        use rupu_providers::ProviderError;
        let failure = match self {
            AssembleError::Grant(_) => return self.into_run_error(),
            AssembleError::AgentLoad { .. } => ProviderError::Preflight(format!(
                "{self}\n  Checked the project agents dir (.rupu/agents/) and the global agents dir."
            )),
            AssembleError::UnknownProvider(_)
            | AssembleError::Skills { .. }
            | AssembleError::ApprovalUnavailable
            | AssembleError::ApprovalPolicy(_)
            | AssembleError::ManagedAdmission(_) => {
                ProviderError::Preflight(self.to_string())
            }
            AssembleError::ProviderBuild {
                provider, source, ..
            } => ProviderError::AuthConfig(format!(
                "{provider}: {source}\n  Run: rupu auth login --provider {provider} --mode <api-key|sso>"
            )),
        };
        rupu_agent::record_unstarted_run(run, failure)
    }
}

/// A run's provider, built ahead of its assembly ([`RunAssembler::prepare_provider`]):
/// `rupu run` builds it before cloning a target repo, so a missing
/// credential fails the command before anything is written.
pub struct PreparedProvider {
    pub provider_name: String,
    pub model: String,
    provider: Box<dyn rupu_providers::LlmProvider>,
    pin: PinRule,
    /// Limits known ahead, used as they are ([`Self::injected`]).
    limits: Option<rupu_providers::model_limits::ModelLimits>,
}

impl PreparedProvider {
    /// A provider the site built itself — a test's mock provider — under
    /// `provider_name` / `model`, with `limits` used as they are (`None` =
    /// resolved through the provider like any run's). The agent's pins
    /// apply as for its own provider and model. Production sites build
    /// theirs with [`RunAssembler::prepare_provider`].
    pub fn injected(
        provider_name: impl Into<String>,
        model: impl Into<String>,
        provider: Box<dyn rupu_providers::LlmProvider>,
        agent: &rupu_agent::AgentSpec,
        limits: Option<rupu_providers::model_limits::ModelLimits>,
    ) -> Self {
        Self {
            provider_name: provider_name.into(),
            model: model.into(),
            provider,
            pin: PinRule::for_run(agent, false, false),
            limits,
        }
    }
}

/// Without an exact ownership handoff, assembly cannot reuse a managed run's
/// identity. An entrypoint may explicitly publish an unowned entry only after
/// acquiring that run's exclusive execution claim. Never clear evidence here.
fn validate_unowned_run_entry(directory: &std::path::Path) -> std::io::Result<()> {
    match crate::managed_execution::read_owner(directory) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "run identity is managed; an exact handoff or an exclusive unowned execution claim is required",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn claim_agent_execution(
    collection: &std::path::Path,
    run: &str,
) -> std::io::Result<Option<crate::managed_execution::ExecutionLease>> {
    #[cfg(unix)]
    {
        crate::managed_execution::ExecutionLease::claim(collection, run).map(Some)
    }
    #[cfg(not(unix))]
    {
        let _ = (collection, run);
        Ok(None)
    }
}

fn read_agent_owner(
    directory: &std::path::Path,
) -> std::io::Result<Option<crate::managed_work::OwnerStamp>> {
    match crate::managed_execution::read_owner(directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        other => other,
    }
}

/// Only another round of the same live Agentiflow parent may reuse this logical
/// agent identity. A fresh run never adopts an existing sidecar or old history.
fn managed_agent_predecessor(
    parent: &crate::managed_work::Context,
    origin: &Origin,
    run: &str,
    directory: &std::path::Path,
) -> std::io::Result<Option<crate::managed_work::OwnerStamp>> {
    let previous = read_agent_owner(directory)?;
    let Some(previous) = previous else {
        if std::fs::symlink_metadata(directory.join(crate::managed_execution::FILE_NAME)).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "managed agent refuses an existing unowned execution identity",
            ));
        }
        return Ok(None);
    };
    if !matches!(origin, Origin::FlowLead { .. })
        || previous.kind != "agent_run"
        || previous.target != run
        || previous.instance_id != parent.instance_id
        || previous.parent_intent != parent.parent_intent
        || parent.parent_intent.is_none()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "managed agent refuses an existing execution identity",
        ));
    }
    if parent.lock_owner(&previous)?.state() != crate::managed_work::IntentState::Terminal {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "previous lead round has not finished",
        ));
    }
    Ok(Some(previous))
}

/// Resolve intentional existing aliases once, then create only the missing
/// normal components without following links. The journal records the actual
/// transcript directory, including project roots outside RUPU_HOME.
fn managed_transcript_directory(path: &std::path::Path) -> std::io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut ancestor = absolute.as_path();
    let mut missing = Vec::new();
    while !ancestor.try_exists()? {
        if missing.len() >= 64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "transcript directory nesting exceeds limit",
            ));
        }
        let name = ancestor.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid transcript directory",
            )
        })?;
        missing.push(name.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid transcript directory",
            )
        })?;
    }
    let root = ancestor.canonicalize()?;
    let mut directory = root.clone();
    for name in missing.into_iter().rev() {
        directory.push(name);
    }
    crate::managed_execution::ensure_directory(&root, &directory)?;
    Ok(directory)
}

/// A session Stop is authority for its exact top-level turn only. Managed
/// children have their own receipt/watch and must not inherit this token merely
/// because a launch site reused its parent's service bundle.
fn session_stop_source<'a>(
    origin: &Origin,
    linked: bool,
    source: Option<&'a tokio_util::sync::CancellationToken>,
) -> Option<&'a tokio_util::sync::CancellationToken> {
    source.filter(|_| matches!(origin, Origin::SessionTurn { .. }) && !linked)
}

fn owned_agent_stop_token(
    origin: &Origin,
    linked: bool,
    source: Option<&tokio_util::sync::CancellationToken>,
) -> tokio_util::sync::CancellationToken {
    session_stop_source(origin, linked, source)
        .map(tokio_util::sync::CancellationToken::child_token)
        .unwrap_or_default()
}

/// The agent's durable lifecycle, independent from its process or parent turn.
/// While ready but not started, dropping it proves only cancellation before
/// execution. During assembly/provider work, the bounded future wrapper owns
/// the receipt and destroys that work before finalizing this coordinator.
struct ManagedAgentRun {
    context: crate::managed_work::Context,
    stamp: crate::managed_work::OwnerStamp,
    monitor: tokio::task::JoinHandle<()>,
    finish_on_drop: bool,
    drop_outcome: &'static str,
}

impl ManagedAgentRun {
    fn new(
        context: crate::managed_work::Context,
        stamp: crate::managed_work::OwnerStamp,
        cancel: tokio_util::sync::CancellationToken,
    ) -> std::io::Result<Self> {
        let watch = context.cancellation_watch(&stamp)?;
        let monitor = tokio::spawn(async move {
            loop {
                match watch.is_requested() {
                    Ok(false) => {}
                    Ok(true) => {
                        cancel.cancel();
                        break;
                    }
                    Err(error) => {
                        // Fail closed on lost ownership evidence; never carry on
                        // inference after the exact cancellation channel is lost.
                        tracing::warn!(error = %error, "managed cancellation observation failed");
                        cancel.cancel();
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        });
        Ok(Self {
            context,
            stamp,
            monitor,
            finish_on_drop: true,
            drop_outcome: "cancelled_before_execution",
        })
    }
}

impl Drop for ManagedAgentRun {
    fn drop(&mut self) {
        self.monitor.abort();
        if self.finish_on_drop {
            // No provider future exists in this phase. The assembly/provider
            // wrappers disable this path while they own destruction ordering.
            if let Err(error) = self.context.finish(&self.stamp, self.drop_outcome) {
                tracing::warn!(%error, "unstarted agent ended but ownership remains unresolved");
            }
        }
    }
}

/// A run ready to start: its options, and what the assembler opened for it.
pub struct AssembledRun {
    pub opts: AgentRunOpts,
    /// The run's netflow capture, when the assembler built the sink:
    /// finished when the run ends.
    netflow: Option<crate::netflow::RunNetflow>,
    /// The in-process parent this run borrows an admission slot from.
    parent_run_id: Option<String>,
    /// The run goes through admission ([`OriginDefaults::admission`]).
    admission: bool,
    /// The ledger the run's usage hook appends to, for the record.
    pub usage_ledger: Option<PathBuf>,
    managed: Option<ManagedAgentRun>,
    execution_lease: Option<crate::managed_execution::ExecutionLease>,
}

impl AssembledRun {
    /// Who the run is.
    pub fn identity(&self) -> &RunIdentity {
        self.opts.identity()
    }

    /// Take an admission slot (lending from an in-process parent) and run
    /// the agent loop; finish the run's netflow capture at the end.
    pub async fn run(self) -> RunExit {
        self.admit().await.run().await
    }

    /// Take the run's admission slot (lending from an in-process parent),
    /// waiting for one when the machine is at its ceiling. The returned run
    /// says how long it waited ([`AdmittedRun::permit`]).
    pub async fn admit(self) -> AdmittedRun {
        let AssembledRun {
            opts,
            netflow,
            parent_run_id,
            admission,
            managed,
            execution_lease,
            ..
        } = self;
        let permit = if admission {
            let acquire =
                crate::admission::acquire_run(&opts.identity().run_id, parent_run_id.as_deref());
            let pause = opts.pause.clone().unwrap_or_default();
            let cancel = opts
                .tool_context
                .services
                .active_run_cancel
                .clone()
                .unwrap_or_default();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                _ = pause.cancelled() => None,
                permit = acquire => Some(permit),
            }
        } else {
            None
        };
        if let Some(permit) = permit.as_ref().filter(|p| p.throttled()) {
            tracing::info!(
                run_id = %opts.identity().run_id,
                waited_for_slot_ms = permit.waited_for_slot.as_millis() as u64,
                waited_for_memory_ms = permit.waited_for_memory.as_millis() as u64,
                memory_timed_out = permit.memory_timed_out,
                "admission throttled the run"
            );
        }
        AdmittedRun {
            opts,
            netflow,
            permit,
            managed,
            execution_lease,
        }
    }
}

/// An assembled run holding its admission slot ([`AssembledRun::admit`]).
pub struct AdmittedRun {
    opts: AgentRunOpts,
    netflow: Option<crate::netflow::RunNetflow>,
    permit: Option<crate::admission::JobPermit>,
    managed: Option<ManagedAgentRun>,
    execution_lease: Option<crate::managed_execution::ExecutionLease>,
}

impl AdmittedRun {
    /// Startup services inspect the admitted run before the provider loop.
    /// Identity stays immutable after admission.
    pub fn options(&self) -> &AgentRunOpts {
        &self.opts
    }

    /// Install a lifecycle wrapper after acquiring the parent's admission
    /// slot. Restored in-process children can then borrow that slot, even
    /// at a concurrency ceiling of one. The run's identity is unchanged.
    pub fn replace_launcher(&mut self, launcher: Arc<dyn rupu_tools::Launcher>) {
        self.opts.tool_context.services.launcher = Some(launcher);
    }

    /// The slot it holds — how long it waited for it. `None` for an origin
    /// that skips admission.
    pub fn permit(&self) -> Option<&crate::admission::JobPermit> {
        self.permit.as_ref()
    }

    /// Run the agent loop; release the slot and finish the run's netflow
    /// capture at the end.
    pub async fn run(self) -> RunExit {
        let AdmittedRun {
            opts,
            netflow,
            permit,
            managed,
            execution_lease,
        } = self;
        if let Some(mut owned) = managed {
            let context = owned.context.clone();
            let stamp = owned.stamp.clone();
            owned.finish_on_drop = false;
            // Keep the lease, monitor and capacity permit outside the inner
            // future. Its explicit owner destroys all provider/tool work first,
            // records only this coordinator, then releases these resources.
            crate::managed_operation::run_existing(
                context,
                stamp,
                async move {
                    let exit = rupu_agent::run_agent_full(opts).await;
                    if let Some(n) = netflow {
                        n.finish().await;
                    }
                    exit
                },
                (owned, execution_lease, permit),
            )
            .await
        } else {
            let exit = crate::managed_work::scope(None, rupu_agent::run_agent_full(opts)).await;
            drop(permit);
            if let Some(n) = netflow {
                n.finish().await;
            }
            drop(execution_lease);
            exit
        }
    }
}

/// The one entry point for running an agent: assemble `spec`, take an
/// admission slot, run the loop (W3 §3.1).
pub async fn run_agent(
    assembler: &RunAssembler,
    spec: LaunchSpec,
) -> Result<RunExit, AssembleError> {
    Ok(assembler.assemble(spec).await?.run().await)
}

/// Turns [`LaunchSpec`]s into runs. Built once per process (or per root
/// run); caches the config-derived maps.
pub struct RunAssembler {
    ctx: AssemblyContext,
    openai_compatible: HashMap<String, OpenAiCompatibleParams>,
    limits_ctx: LimitsContext,
    bash: BashConfig,
}

/// A run's `[bash]` settings from the layered config.
/// The provider model-config default for OpenAI's Daybreak `cyber` access
/// program: the `cyber` of the `[[providers.<provider>.models]]` entry whose
/// `id` matches this run's model. An unknown token is ignored with a warning
/// (rupu-config is a leaf crate, so the value is stored and validated here).
fn config_model_cyber(
    providers: &BTreeMap<String, rupu_config::ProviderConfig>,
    provider_name: &str,
    model: &str,
) -> Option<rupu_providers::types::CyberAccessProgram> {
    let raw = providers
        .get(provider_name)?
        .models
        .iter()
        .find(|m| m.id == model)?
        .cyber
        .as_deref()?;
    match raw.parse() {
        Ok(program) => Some(program),
        Err(e) => {
            tracing::warn!(
                provider = provider_name,
                model,
                value = raw,
                "ignoring invalid cyber access program in provider model config: {e}"
            );
            None
        }
    }
}

fn bash_config(config: &rupu_config::Config) -> BashConfig {
    BashConfig {
        env_allowlist: config.bash.env_allowlist.clone().unwrap_or_default(),
        timeout_secs: config
            .bash
            .timeout_secs
            .unwrap_or(BashConfig::DEFAULT_TIMEOUT_SECS),
    }
}

impl RunAssembler {
    pub fn new(ctx: AssemblyContext) -> Self {
        let openai_compatible = provider_factory::openai_compatible_map(&ctx.config.providers);
        let limits_ctx = LimitsContext::from_config(&ctx.config, &ctx.global);
        let bash = bash_config(&ctx.config);
        Self {
            ctx,
            openai_compatible,
            limits_ctx,
            bash,
        }
    }

    pub fn context(&self) -> &AssemblyContext {
        &self.ctx
    }

    /// The tool context of a caller that is not an agent run (spec W4
    /// §3.3): an `action:` workflow step or the control plane's MCP catalog. `identity` is
    /// the caller's (an action step's workflow run, an MCP server session);
    /// the workspace carries the config's `[bash]`, and the services are what
    /// such a caller provides — the context's SCM registry, its findings base
    /// options and its customer. No launcher, coverage or prompter: there
    /// is no agent loop around these calls. `netflow_sink` is where a
    /// subprocess's flows go (with the context's capture backend); a caller
    /// with no run ledger to attribute them to passes
    /// `rupu_netflow::NullSink` (see `crate::netflow`).
    pub fn call_site_context(
        &self,
        identity: RunIdentity,
        workspace: &WorkspaceBinding,
        netflow_sink: Arc<dyn rupu_netflow::FlowSink>,
    ) -> ToolContext {
        ToolContext {
            identity: Arc::new(identity),
            workspace: WorkspaceScope {
                id: workspace.id.clone(),
                path: workspace.path.clone(),
                bash: self.bash.clone(),
                read_roots: Vec::new(),
            },
            services: ToolServices {
                scm: self.ctx.scm.clone(),
                subprocess_environment: crate::managed_subprocess::capture(Some(&self.ctx.global))
                    .unwrap_or_else(|_| rupu_tools::SubprocessEnvironment::unavailable()),
                findings: Some(self.ctx.findings.clone()),
                netflow_sink: Some(netflow_sink),
                net_capture: self.ctx.net_capture.clone(),
                customer: self.ctx.customer.clone(),
                catalog: self.ctx.catalog.clone(),
                ..Default::default()
            },
            call: Default::default(),
        }
    }

    /// This assembler with `findings` as its runs' base findings options —
    /// for a site that can only resolve its engagement once its workspace
    /// exists (`rupu run` clones it after building the provider).
    pub fn with_findings(mut self, findings: rupu_coverage::FindingWriteOptions) -> Self {
        self.ctx.findings = findings;
        self
    }

    fn providers(&self) -> &BTreeMap<String, rupu_config::ProviderConfig> {
        &self.ctx.config.providers
    }

    /// The provider and model a run of `agent` resolves to, with `overrides`.
    pub fn resolve_provider_model(
        &self,
        agent: &rupu_agent::AgentSpec,
        overrides: &Overrides,
    ) -> (String, String) {
        let cfg = &self.ctx.config;
        let provider = provider_factory::resolve_provider_name(
            overrides.provider.as_deref().or(agent.provider.as_deref()),
            cfg.default_provider.as_deref(),
        );
        let model = provider_factory::resolve_model(
            overrides.model.as_deref().or(agent.model.as_deref()),
            cfg.default_model.as_deref(),
            self.openai_compatible
                .get(&provider)
                .map(|p| p.default_model.as_str()),
        );
        (provider, model)
    }

    /// The provider and model the run `spec` will run on: the provider it
    /// was handed, else what it resolves to ([`Self::resolve_provider_model`]).
    pub fn provider_model_of(&self, spec: &LaunchSpec) -> (String, String) {
        match &spec.services.provider {
            Some(p) => (p.provider_name.clone(), p.model.clone()),
            None => self.resolve_provider_model(&spec.agent, &spec.overrides),
        }
    }

    /// The usage ledger and coverage stream of the run `run_id` of
    /// `origin`, per its row in [`defaults_for`].
    pub(crate) fn root_ledger_and_stream(
        &self,
        origin: &Origin,
        run_id: &str,
    ) -> (Option<UsageLedger>, Option<PathBuf>) {
        let d = defaults_for(origin);
        let runs = self.ctx.global.join("runs");
        let parent = match origin {
            Origin::SubAgent { parent } => Some(parent),
            _ => None,
        };
        let ledger = match &d.usage {
            UsageRoot::OwnRun => Some(UsageLedger::open(runs.join(run_id).join("usage.jsonl"))),
            // An in-memory workflow run (no run store, so no id) keeps none.
            UsageRoot::WorkflowRun(id) if id.is_empty() => None,
            UsageRoot::WorkflowRun(id) => {
                Some(UsageLedger::open(runs.join(id).join("usage.jsonl")))
            }
            UsageRoot::Parent => parent.and_then(|p| p.usage.clone()),
            UsageRoot::Dir(dir) => Some(UsageLedger::open(dir.join("usage.jsonl"))),
        };
        let stream = match d.coverage_stream {
            CoverageStream::None => None,
            CoverageStream::Own => Some(rupu_coverage::stream_path(&runs, run_id)),
            CoverageStream::Parent => parent.and_then(|p| p.coverage_stream.clone()),
        };
        (ledger, stream)
    }

    /// Resolve and build the provider a run of `agent` uses: overrides,
    /// else the agent, else config; the agent's pins as they apply to it;
    /// its config through [`ProviderConfig::for_agent`]; its requests into
    /// `sink` (the run's netflow sink).
    pub async fn prepare_provider(
        &self,
        agent: &rupu_agent::AgentSpec,
        overrides: &Overrides,
        sink: Arc<dyn rupu_netflow::FlowSink>,
    ) -> Result<PreparedProvider, AssembleError> {
        let (provider_name, model) = self.resolve_provider_model(agent, overrides);
        if !provider_factory::is_dispatchable_provider(&provider_name, self.providers()) {
            return Err(AssembleError::UnknownProvider(provider_name));
        }
        let (agent_provider, agent_model) =
            self.resolve_provider_model(agent, &Overrides::default());
        let pin = PinRule::for_run(agent, provider_name != agent_provider, model != agent_model);
        let provider_config = ProviderConfig::for_agent(
            &provider_name,
            self.providers(),
            AgentProviderSettings {
                oauth_prefix: agent.anthropic_oauth_prefix,
                prompt_cache: agent.anthropic_prompt_cache,
            },
            Some(self.ctx.config.recovery.server_side_fallback),
        );
        let built = provider_factory::build_for_provider_with_config(
            &provider_name,
            &model,
            pin.auth,
            self.ctx.resolver.as_ref(),
            &provider_config,
            sink,
        )
        .await;
        match built {
            Ok((_mode, provider)) => Ok(PreparedProvider {
                provider_name,
                model,
                provider,
                pin,
                limits: None,
            }),
            Err(source) => Err(AssembleError::ProviderBuild {
                provider: provider_name,
                model,
                source,
            }),
        }
    }

    /// The skills a run of `agent` with `overrides` is given (spec §2.4),
    /// resolved against this assembler's layers by [`resolve_agent_skills`]
    /// with the launch's own entries as reason `launch`. [`Self::assemble`]
    /// calls it unless the launch brings its own ([`LaunchServices::skills`]).
    pub async fn resolve_skills(
        &self,
        agent: &rupu_agent::AgentSpec,
        overrides: &Overrides,
    ) -> Result<Option<Arc<rupu_skills::ResolvedSkills>>, AssembleError> {
        let dirs = rupu_skills::LayerDirs::for_layers(
            &self.ctx.global,
            self.ctx
                .project_root
                .as_ref()
                .map(|p| p.join(".rupu"))
                .as_deref(),
        )
        .with_overlay(overrides.skill_overlay.clone());
        resolve_agent_skills(&dirs, agent, overrides, rupu_skills::SkillReason::Launch).await
    }

    /// [`Self::resolve_skills`] for the run whose transcript is
    /// `transcript_path`, recording a failure as [`Self::assemble`] does: as
    /// when its grant fails, the run's (empty) transcript exists, so whatever
    /// opens it finds the run that failed. A site that resolves a launch's
    /// skills before assembling it (`rupu run`, before a clone) calls this
    /// and hands the result to the launch ([`LaunchServices::skills`]).
    pub async fn resolve_skills_for_launch(
        &self,
        agent: &rupu_agent::AgentSpec,
        overrides: &Overrides,
        transcript_path: &std::path::Path,
    ) -> Result<Option<Arc<rupu_skills::ResolvedSkills>>, AssembleError> {
        let resolved = self.resolve_skills(agent, overrides).await;
        if resolved.is_err() {
            if let Err(w) = rupu_transcript::JsonlWriter::create(transcript_path) {
                tracing::warn!(error = %w, "create the transcript of a run whose skills failed");
            }
        }
        resolved
    }

    /// Build the run `spec` describes. Managed admission precedes resources and
    /// is retained through the memory/concurrency wait and the provider loop.
    pub async fn assemble(&self, spec: LaunchSpec) -> Result<AssembledRun, AssembleError> {
        if std::path::Path::new(&spec.run_id)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(spec.run_id.as_str())
        {
            return Err(AssembleError::ManagedAdmission(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "managed run ID must be one path component",
            )));
        }
        let current =
            crate::managed_work::Context::current().map_err(AssembleError::ManagedAdmission)?;
        let Some(parent) = current else {
            // Assembly is not an exclusive execution claim. An external
            // duplicate must not erase the incumbent's recorded provenance
            // before a later run-store claim can reject that duplicate.
            let collection = self.ctx.global.join("runs");
            let lease = claim_agent_execution(&collection, &spec.run_id)
                .map_err(AssembleError::ManagedAdmission)?;
            #[cfg(unix)]
            {
                let prior = collection
                    .canonicalize()
                    .map_err(AssembleError::ManagedAdmission)?
                    .join(&spec.run_id);
                validate_unowned_run_entry(&prior).map_err(AssembleError::ManagedAdmission)?;
            }
            let mut assembled = crate::managed_work::scope(None, self.assemble_inner(spec)).await?;
            assembled.execution_lease = lease;
            return Ok(assembled);
        };
        let actual_global = self
            .ctx
            .global
            .canonicalize()
            .map_err(AssembleError::ManagedAdmission)?;
        if actual_global != parent.global_dir {
            return Err(AssembleError::ManagedAdmission(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "managed run's storage scope differs from its admitted parent",
            )));
        }
        let owner_path = parent.global_dir.join("runs").join(&spec.run_id);
        let previous = managed_agent_predecessor(&parent, &spec.origin, &spec.run_id, &owner_path)
            .map_err(AssembleError::ManagedAdmission)?;
        let mut admitted = match &previous {
            Some(previous) => parent.begin_continuation(previous, "agent_run", &spec.run_id),
            None => parent.begin("agent_run", &spec.run_id),
        }
        .map_err(AssembleError::ManagedAdmission)?;
        let publication =
            (|| -> std::io::Result<Option<crate::managed_execution::ExecutionLease>> {
                let lease = claim_agent_execution(&parent.global_dir.join("runs"), &spec.run_id)?;
                // The pre-admission observation was only a candidate. The exclusive
                // lease is held now; recheck before replacing any provenance.
                let observed = read_agent_owner(&owner_path)?;
                if observed != previous {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "agent execution owner changed while claiming",
                    ));
                }
                if previous.is_none()
                    && (std::fs::symlink_metadata(owner_path.join("run.json")).is_ok()
                        || std::fs::symlink_metadata(
                            owner_path.join(crate::managed_execution::FILE_NAME),
                        )
                        .is_ok())
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "managed agent refuses an existing run identity",
                    ));
                }
                let transcript_parent = spec.transcript_path.parent().ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "transcript has no parent directory",
                    )
                })?;
                let transcript_root = managed_transcript_directory(transcript_parent)?;
                admitted.record_storage_root("transcripts", &transcript_root)?;
                admitted.record_storage_root("execution", &owner_path)?;
                admitted.record_storage_root("runs", &parent.global_dir.join("runs"))?;
                let transcript_name = spec.transcript_path.file_name().ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "transcript filename missing",
                    )
                })?;
                let bound_transcript = transcript_root.join(transcript_name);
                crate::managed_execution::write_agent_owner(
                    &owner_path,
                    &mut admitted,
                    &bound_transcript,
                )?;
                admitted.set_running(Some(std::process::id()))?;
                Ok(lease)
            })();
        let lease = match publication {
            Ok(lease) => lease,
            Err(error) => {
                // No agent ran. Preserve any incumbent and close only this
                // failed attempt while its admission guard still owns the lock.
                if let Err(recording) = admitted.terminal("failed") {
                    tracing::warn!(error = %recording, "failed agent admission remains unresolved");
                }
                return Err(AssembleError::ManagedAdmission(error));
            }
        };
        let stamp = admitted.stamp().clone();
        let context = admitted.context();
        drop(admitted);
        let cancel = owned_agent_stop_token(
            &spec.origin,
            spec.link.is_some(),
            spec.services.active_run_cancel.as_ref(),
        );
        let mut owned = match ManagedAgentRun::new(context.clone(), stamp.clone(), cancel.clone()) {
            Ok(owned) => owned,
            Err(error) => {
                let _ = context.finish_observed(&stamp, "failed").await;
                return Err(AssembleError::ManagedAdmission(error));
            }
        };
        owned.finish_on_drop = false;
        let cancel_during_assembly = cancel.clone();
        let (result, (mut owned, lease)) = crate::managed_operation::handoff_existing(
            context.clone(), stamp.clone(),
            async {
                tokio::select! {
                    biased;
                    _ = cancel_during_assembly.cancelled() => Err(AssembleError::ManagedAdmission(
                        std::io::Error::new(std::io::ErrorKind::Interrupted, "agent cancelled before execution"))),
                    assembled = self.assemble_inner(spec) => assembled,
                }
            },
            (owned, lease),
        ).await;
        match result {
            Ok(mut assembled) => {
                // The assembly future is gone. This ready/admission-wait phase
                // has no provider work; the execution wrapper takes over later.
                owned.finish_on_drop = true;
                assembled.execution_lease = lease;
                assembled.opts.tool_context.services.active_run_cancel = Some(cancel);
                assembled.managed = Some(owned);
                Ok(assembled)
            }
            Err(error) => {
                let outcome = if cancel.is_cancelled() {
                    "cancelled_before_execution"
                } else {
                    "failed"
                };
                owned.finish_on_drop = true;
                owned.drop_outcome = outcome;
                match context.finish_observed(&stamp, outcome).await {
                    Ok(()) => owned.finish_on_drop = false,
                    Err(observation) => {
                        tracing::warn!(error = %observation, "managed failed assembly remains unresolved");
                    }
                }
                Err(error)
            }
        }
    }

    async fn assemble_inner(&self, mut spec: LaunchSpec) -> Result<AssembledRun, AssembleError> {
        let workflow_strict = match &spec.origin {
            Origin::WorkflowStep {
                workflow_run_id, ..
            } if !workflow_run_id.is_empty() => {
                crate::strict_approval::workflow_required(&self.ctx.global, workflow_run_id)
                    .map_err(AssembleError::ApprovalPolicy)?
            }
            _ => false,
        };
        // An operator-launched harness workflow has no fabricated parent link.
        // Its mode is still a ceiling: each step keeps its stricter declaration.
        let ceiling = spec
            .ceiling
            .or(spec.link.as_ref().map(|l| l.ceiling))
            .or(workflow_strict.then_some(spec.mode));
        let permission = match ceiling {
            Some(ceiling) => PermissionPolicy::for_child(
                ceiling,
                declared_mode(&spec.agent),
                spec.prompter.clone(),
            ),
            None => PermissionPolicy::new(spec.mode, spec.prompter.clone()),
        }
        .with_authorizer(spec.services.authorizer.clone());
        let builtin_session = spec.services.builtin_session_harness
            && matches!(&spec.origin, Origin::SessionTurn { .. })
            && spec.agent.name == rupu_agent::builtin::SESSION_AGENT_NAME;
        // Fail before provider construction or any run resources are opened.
        // A process boundary cannot carry a TTY prompter, and an in-process
        // child without one must not upgrade its own Ask policy to bypass.
        let strict_approval = builtin_session
            || workflow_strict
            || spec.link.as_ref().is_some_and(|link| link.strict_approval)
            || matches!(&spec.origin, Origin::SubAgent { parent } if parent.identity.launch.strict_approval);
        if strict_approval
            && permission.mode() == PermissionMode::Ask
            && !permission.has_approval_channel()
        {
            return Err(AssembleError::ApprovalUnavailable);
        }
        if let Some(authorizer) = permission.authorizer() {
            let mut owner = authorizer.root_owner();
            if owner.workspace_id != spec.workspace.id
                || owner.workspace_path != spec.workspace.path.to_string_lossy()
            {
                return Err(AssembleError::ApprovalUnavailable);
            }
            owner.run_id = spec.run_id.clone();
            match &spec.origin {
                Origin::SessionTurn { session_id, .. }
                    if *session_id == owner.session_id && spec.run_id == owner.root_turn_run_id => {
                }
                Origin::SubAgent { parent } => {
                    owner.parent_run_id = Some(parent.identity.run_id.clone());
                    owner.root_run_id = parent
                        .identity
                        .parent
                        .as_ref()
                        .map(|p| p.root_run_id.clone())
                        .unwrap_or_else(|| parent.identity.run_id.clone());
                }
                _ => return Err(AssembleError::ApprovalUnavailable),
            }
            authorizer
                .check_owner(&owner)
                .await
                .map_err(|_| AssembleError::ApprovalUnavailable)?;
        }
        if builtin_session {
            self.bind_session_catalog(&mut spec).await;
        }
        let mut d = defaults_for(&spec.origin);
        if matches!(&spec.origin, Origin::SessionTurn { .. }) && spec.services.session_orchestration
        {
            d.origin_grant = Some(crate::session_orchestration::grant());
        }
        let cfg = &self.ctx.config;
        let messaging = MessagingGrant::resolve(&spec, d.origin_grant.as_ref());
        if let MessagingGrant::Off(why) = &messaging {
            tracing::debug!(run = %spec.run_id, ?why, "messaging off");
        }

        // Before anything that needs cleaning up.
        let skills = match spec.services.skills.take() {
            Some(skills) => (!skills.is_empty()).then_some(skills),
            None => {
                self.resolve_skills_for_launch(&spec.agent, &spec.overrides, &spec.transcript_path)
                    .await?
            }
        };

        // The coordinator-launched root's netflow stream this run tees into
        // (spec 2026-10-14 remote netflow transport §N1), when that stream
        // has been begun: a process child's link names its root; else the
        // origin's own (`Standalone`), its workflow run's or its in-process
        // parent's. A site that built the sink itself owns that decision,
        // but the stream is still recorded for the run's children.
        let netflow_stream = self.netflow_stream(&spec, &d);
        // The run's netflow sink — built before the provider, which takes it.
        let (sink, netflow) = match spec.services.netflow.clone() {
            Some(sink) => (sink, None),
            None => {
                let netflow = crate::netflow::for_run(
                    &self.ctx.global,
                    self.ctx.project_root.as_deref(),
                    &spec.run_id,
                    &spec.transcript_path,
                    netflow_stream.clone(),
                );
                (netflow.sink.clone(), Some(netflow))
            }
        };
        let prepared = match spec.services.provider.take() {
            Some(p) => Ok(p),
            None => {
                self.prepare_provider(&spec.agent, &spec.overrides, sink.clone())
                    .await
            }
        };
        let PreparedProvider {
            provider_name,
            model,
            mut provider,
            pin: mut pins,
            limits: known_limits,
        } = match prepared {
            Ok(p) => p,
            Err(e) => {
                if let Some(n) = netflow {
                    n.finish().await;
                }
                return Err(e);
            }
        };
        // OpenAI Daybreak `cyber` precedence: `rupu run --cyber` (override) >
        // the agent's `cyber:` frontmatter (already on the pin, dropped by
        // PinRule on a cross-provider/model hop) > the provider model-config
        // default. A pin set at run start follows the run's hops via the
        // runner's `OriginPins` (same-model filter).
        pins.pins.openai_cyber = spec
            .overrides
            .cyber
            .or(pins.pins.openai_cyber)
            .or_else(|| config_model_cyber(self.providers(), &provider_name, &model));
        let agent = &spec.agent;
        let settings = AgentProviderSettings {
            oauth_prefix: agent.anthropic_oauth_prefix,
            prompt_cache: agent.anthropic_prompt_cache,
        };

        // Limits: an injected provider's as they are, else a session's (or
        // the lead's previous round's) stored ones unless unresolved, else
        // resolved through the provider (agent pin → config → live model
        // list → unknown).
        let limits =
            match known_limits.or(spec.overrides.limits.clone().filter(|l| !l.is_unresolved())) {
                Some(l) => rupu_providers::model_limits::ModelLimits { note: None, ..l },
                None => {
                    crate::model_limits::resolve(
                        pins.limits,
                        &provider_name,
                        &model,
                        provider.as_mut(),
                        &self.limits_ctx,
                    )
                    .await
                }
            };
        let mut recovery = recovery_opts(
            &cfg.recovery,
            agent.fallbacks.as_deref(),
            self.ctx.resolver.clone(),
            cfg.providers.clone(),
            self.limits_ctx.clone(),
            sink.clone(),
            AgentOverrides {
                oauth_prefix: settings.oauth_prefix,
                prompt_cache: settings.prompt_cache,
                auth: pins.auth,
                origin_provider: provider_name.clone(),
            },
        );
        // `[compaction]` bounds the run's summariser requests, and so does
        // the model's long-context price boundary when the built-in price
        // table knows one: a request past it is billed at the long rates as
        // a whole. It is the run's starting model's boundary; a fallback hop
        // keeps it (the cap only ever makes summary requests smaller).
        recovery.compaction = rupu_agent::CompactionCaps {
            summary_input_max_tokens: cfg.compaction.summary_input_cap(),
            price_tier_boundary: rupu_config::pricing::long_context_boundary(
                &provider_name,
                &model,
            ),
        };

        // Who launched this run: an in-process parent, or one across a
        // process boundary (`--launch-*`, D18).
        let (parent, depth) = match (&spec.origin, &spec.link) {
            (Origin::SubAgent { parent }, _) => (
                Some(ParentLink {
                    run_id: parent.identity.run_id.clone(),
                    codename: parent.identity.codename.clone(),
                    root_run_id: parent
                        .identity
                        .parent
                        .as_ref()
                        .map(|p| p.root_run_id.clone())
                        .unwrap_or_else(|| parent.identity.run_id.clone()),
                }),
                parent.identity.depth + 1,
            ),
            (_, Some(link)) => (
                Some(ParentLink {
                    run_id: link.parent_run.clone(),
                    codename: spec
                        .codename
                        .as_deref()
                        .and_then(|c| c.rsplit_once('>'))
                        .map(|(p, _)| p.to_string()),
                    root_run_id: link.root_run.clone(),
                }),
                link.depth,
            ),
            _ => (None, 0),
        };

        let (ledger, coverage_stream) = self.root_ledger_and_stream(&spec.origin, &spec.run_id);
        let (launch, connector_cap) = self.launch_scope(
            &spec,
            ledger.as_ref().map(|l| l.path().to_path_buf()),
            !messaging.takes_part(),
            strict_approval,
        );
        // A process child (or a run under one) also copies each call to the
        // launch tree's root ledger, for a budget over the tree (L5); its own
        // ledger stays what every report reads.
        let rollup = launch.rollup_root.clone().map(UsageLedger::open);
        let identity = RunIdentity {
            run_id: spec.run_id.clone(),
            codename: spec.codename.clone(),
            agent: agent.name.clone(),
            provider: provider_name.clone(),
            model: model.clone(),
            depth,
            parent,
            surface: d.surface,
            scope_name: d.scope_name.clone(),
            step_id: d.step_id.clone(),
            launch,
            launch_skills: spec.overrides.skills.clone(),
            launch_preload_skills: spec.overrides.preload_skills.clone(),
            launch_args: spec.overrides.launch_args.clone(),
        };

        let message_bus = self.message_space(&spec);
        let work_execution_id = format!("exec_{}", ulid::Ulid::new());
        let mut work_queue_unavailable_reason = None;
        let work_queue = if messaging.takes_part() {
            message_bus.as_ref().and_then(|bus| {
                match crate::services::work_queue::bind(
                    &self.ctx.global,
                    self.ctx.project_root.as_deref(),
                    &spec,
                    Arc::clone(bus),
                    work_execution_id.clone(),
                ) {
                    Ok(queue) => Some(queue),
                    Err(reason) => {
                        tracing::debug!(run = %spec.run_id, %reason, "durable Queue unavailable for this execution");
                        work_queue_unavailable_reason = Some(reason);
                        None
                    }
                }
            })
        } else {
            work_queue_unavailable_reason = Some("messaging is disabled for this launch".into());
            None
        };
        if work_queue.is_none() && work_queue_unavailable_reason.is_none() {
            work_queue_unavailable_reason = Some("launch has no message space".into());
        }
        let findings =
            self.ctx
                .findings
                .clone()
                .with_profile(rupu_coverage::FindingProfile::resolve(
                    spec.overrides.findings_profile,
                    spec.overrides.findings_default,
                    agent.findings_profile,
                ));
        let mut tool_context = ToolContext {
            identity: Arc::new(identity),
            workspace: WorkspaceScope {
                id: spec.workspace.id.clone(),
                path: spec.workspace.path.clone(),
                bash: self.bash.clone(),
                read_roots: skills.as_ref().map(|s| s.read_roots()).unwrap_or_default(),
            },
            services: ToolServices {
                active_run_cancel: session_stop_source(
                    &spec.origin,
                    spec.link.is_some(),
                    spec.services.active_run_cancel.as_ref(),
                )
                .cloned(),
                tool_catalog: spec.services.tool_catalog.clone(),
                session_reads: spec.services.session_reads.clone().filter(|_| {
                    matches!(&spec.origin, Origin::SessionTurn { .. }) && spec.link.is_none()
                }),
                launcher: spec.services.launcher.clone().filter(|_| d.launcher),
                workflow_generator: spec
                    .services
                    .workflow_generator
                    .clone()
                    .filter(|_| d.launcher),
                scm: self.ctx.scm.clone().filter(|_| d.scm),
                findings: Some(findings),
                // The agent loop sets the writer and the concern catalog it
                // owns.
                coverage_writer: None,
                coverage_catalog: None,
                coverage_stream: coverage_stream.clone(),
                netflow_stream,
                netflow_sink: Some(sink),
                net_capture: self.ctx.net_capture.clone(),
                subprocess_environment: crate::managed_subprocess::capture(Some(&self.ctx.global))
                    .map_err(AssembleError::ManagedAdmission)?,
                customer: self.ctx.customer.clone(),
                // The agent loop sets it from the permission policy.
                prompter: None,
                authorizer: spec.services.authorizer.clone(),
                message_bus: message_bus.clone().filter(|_| messaging.takes_part()),
                message_space: message_bus.clone(),
                work_queue: work_queue.clone(),
                work_queue_unavailable_reason,
                run_status: spec.services.run_status.clone(),
                catalog: spec
                    .services
                    .catalog
                    .clone()
                    .or_else(|| self.ctx.catalog.clone())
                    .filter(|_| d.catalog),
                skills: skills.clone(),
            },
            call: Default::default(),
        };

        let concerns = spec
            .overrides
            .concerns
            .clone()
            .or(agent.concerns.clone())
            .map(|block| rupu_agent::RunConcerns {
                block,
                full_mode_max_concerns: self
                    .ctx
                    .config
                    .coverage
                    .full_mode_max_concerns
                    .unwrap_or(rupu_coverage::DEFAULT_FULL_MODE_THRESHOLD),
            });
        let grant = rupu_agent::grant::resolve_run_grant(rupu_agent::grant::RunGrantInputs {
            declared: agent.tools.as_deref(),
            step_actions: &d.step_actions,
            connector_cap: connector_cap.as_deref(),
            concerns: concerns.is_some(),
            origin: d.origin_grant.as_ref(),
            messaging: messaging.ambient().as_ref(),
            tool_context: &tool_context,
            alias_scope: d.alias_scope,
        });
        let grant = match grant.and_then(|mut grant| {
            rupu_tools::tool_ceiling::apply_with_frozen_remote(
                &mut grant,
                spec.overrides.tool_ceiling.as_deref(),
                spec.overrides
                    .tool_ceiling_frozen_remote_names
                    .iter()
                    .cloned(),
            )?;
            Ok(grant)
        }) {
            Ok(g) => g,
            Err(e) => {
                // As when the loop resolved it: the run's transcript exists
                // (empty), so a parent, a session or the CP that opens it
                // finds the run that failed.
                if let Err(w) = rupu_transcript::JsonlWriter::create(&spec.transcript_path) {
                    tracing::warn!(error = %w, "create the transcript of a run whose grant failed");
                }
                if let Some(n) = netflow {
                    n.finish().await;
                }
                return Err(e.into());
            }
        };

        // The connector tools this run ended up narrowed to are its
        // children's cap.
        let launch = &mut Arc::make_mut(&mut tool_context.identity).launch;
        launch.connector_cap = grant
            .connector_cap
            .as_ref()
            .map(|c| c.iter().map(|n| n.to_string()).collect());
        launch.granted_connectors = grant
            .entries
            .values()
            .filter(|e| e.descriptor.is_connector())
            .map(|e| e.canonical.to_string())
            .collect();

        let usage_ledger = ledger.as_ref().map(|l| l.path().to_path_buf());
        let parent_run = spec
            .origin
            .parent_run_id()
            .or(spec.link.as_ref().map(|l| l.parent_run.as_str()))
            .map(str::to_string);
        let ledger_hook = ledger.map(|l| {
            l.hook(
                d.ledger_tag.clone(),
                spec.run_id.clone(),
                parent_run.clone(),
                spec.transcript_path.clone(),
                agent.name.clone(),
                None,
            )
        });
        // In the root's ledger a launched run is attributed through its
        // parent chain, never to a root step that shares its step id.
        let rollup_hook = rollup.map(|l| {
            l.hook(
                crate::usage_ledger::LedgerTag {
                    rollup: true,
                    ..Default::default()
                },
                spec.run_id.clone(),
                parent_run,
                spec.transcript_path.clone(),
                agent.name.clone(),
                None,
            )
        });
        let hooks = Hooks {
            on_tool_call: spec.hooks.on_tool_call.clone(),
            on_usage: chain_usage(
                ledger_hook,
                chain_usage(rollup_hook, spec.hooks.on_usage.clone()),
            ),
        };

        let system_prompt = system_prompt_for(agent, &spec.overrides, skills.as_deref());
        let parent_run_id = spec.origin.parent_run_id().map(str::to_string);
        let parent_run_id_for_space = tool_context
            .identity
            .parent
            .as_ref()
            .map(|p| p.run_id.clone());
        let launched = spec.link.is_some();
        let spec_origin = spec.origin.clone();
        let LaunchSpec {
            agent,
            transcript_path,
            prompt,
            overrides,
            stream,
            pause,
            mut collectors,
            ..
        } = spec;
        // A run in a message space joins it and hears what is said in it
        // before every model call (spec F1a §3.1, §5).
        if let Some(bus) = &message_bus {
            let member = rupu_fleet::Member {
                work_execution_id: work_queue.as_ref().map(|_| work_execution_id.clone()),
                codename: tool_context.identity.codename.clone(),
                agent: agent.name.clone(),
                run_id: tool_context.identity.run_id.clone(),
                step_id: tool_context.identity.step_id.clone(),
                unit: match &spec_origin {
                    Origin::WorkflowStep { unit: Some(u), .. } => {
                        Some(u.key.clone().unwrap_or_else(|| u.index.to_string()))
                    }
                    _ => None,
                },
                kind: crate::services::messaging::member_kind(&spec_origin, launched).into(),
                parent_run_id: parent_run_id_for_space.clone(),
                pid: Some(std::process::id()),
            };
            // Every run joins as it starts, so the operator can reach any of
            // them, messaging tools or not (F1b).
            let joining = Arc::clone(bus);
            match tokio::task::spawn_blocking(move || joining.join(member)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "could not join the run's message space")
                }
                Err(e) => tracing::warn!(error = %e, "could not join the run's message space"),
            }
            collectors.extend(crate::services::messaging::collectors(bus));
            if let Some(queue) = work_queue {
                collectors.push(Arc::new(crate::services::work_queue::QueueCollector {
                    queue,
                }));
            }
        }
        // A run that can launch hears about its unfinished children every
        // turn (W7 §3.6).
        if let Some(launcher) = &tool_context.services.launcher {
            collectors.push(Arc::new(crate::children::ChildrenCollector::new(
                Arc::clone(launcher),
                Arc::clone(&tool_context.identity),
            )));
        }

        Ok(AssembledRun {
            opts: AgentRunOpts {
                system_prompt,
                prompt,
                provider,
                limits,
                recovery,
                permission,
                grant,
                alias_scope: d.alias_scope,
                tool_context,
                pins: pins.pins,
                concerns,
                max_turns: overrides.max_turns.or(agent.max_turns).unwrap_or(50),
                stream,
                hooks,
                pause,
                collectors,
                transcript_path,
            },
            netflow,
            parent_run_id,
            admission: d.admission,
            usage_ledger,
            managed: None,
            execution_lease: None,
        })
    }
}

impl RunAssembler {
    /// The netflow stream the run `spec` tees its ledger lines into (spec
    /// 2026-10-14 remote netflow transport §N1), if its root has begun one.
    /// The candidate, in order: a `LaunchLink`'s root (its usage root's
    /// directory); then by origin, the run's own directory (`Standalone`),
    /// its workflow run's, or its in-process parent's stream under this
    /// run's id. A session turn, a flow lead or a flow unit without a link
    /// tees nowhere. `None` unless the candidate has a `begin` line.
    fn netflow_stream(
        &self,
        spec: &LaunchSpec,
        d: &OriginDefaults,
    ) -> Option<rupu_netflow::NetflowStream> {
        let runs = self.ctx.global.join("runs");
        match (&spec.link, d.netflow_stream, &spec.origin) {
            (Some(link), _, _) => crate::netflow::link_stream(link, &spec.run_id),
            (None, NetflowStreamRoot::Own, _) => {
                crate::netflow::stream_for(&runs.join(&spec.run_id), &spec.run_id)
            }
            (
                None,
                NetflowStreamRoot::WorkflowRun,
                Origin::WorkflowStep {
                    workflow_run_id, ..
                },
            ) if !workflow_run_id.is_empty() => {
                crate::netflow::stream_for(&runs.join(workflow_run_id), &spec.run_id)
            }
            (None, NetflowStreamRoot::Parent, Origin::SubAgent { parent }) => parent
                .netflow_stream
                .as_ref()
                .map(|s| rupu_netflow::NetflowStream {
                    path: s.path.clone(),
                    ledger_id: spec.run_id.clone(),
                }),
            _ => None,
        }
    }

    /// The run's bus on its message space (spec F1a): the one the site
    /// handed it (an agentiflow's lead and units, a child sharing its
    /// parent's), else one on its origin's own space. Whether the run takes
    /// part — is offered the messaging tools — is [`MessagingGrant`]'s call
    /// (spec F1d); either way the bus is where its children and the
    /// operator reach it.
    fn message_space(&self, spec: &LaunchSpec) -> Option<Arc<rupu_fleet::Bus>> {
        if let Some(bus) = &spec.services.message_bus {
            return Some(Arc::clone(bus));
        }
        let space =
            crate::services::messaging::space_dir(&self.ctx.global, &spec.origin, &spec.run_id)?;
        let address =
            crate::services::messaging::address_of(spec.codename.as_deref(), &spec.run_id);
        let bus = rupu_fleet::Bus::open(&space, address)
            .with_caps(crate::services::messaging::caps(&self.ctx.config));
        // A session's agent stays reachable between its turns.
        let bus = match spec.origin {
            Origin::SessionTurn { .. } => bus.staying(),
            _ => bus,
        };
        Some(Arc::new(bus))
    }

    /// The built-in root may dispatch catalog entries without a project-local
    /// allowlist. Resolve actual installed names at the start of each turn;
    /// normal launch caps, child checks and permissions still apply. A broken
    /// agent catalog does not prevent the root from helping repair that project.
    async fn bind_session_catalog(&self, spec: &mut LaunchSpec) {
        let catalog = spec
            .services
            .catalog
            .clone()
            .or_else(|| self.ctx.catalog.clone());
        let (agents, workflows) = match catalog {
            Some(catalog) => tokio::task::spawn_blocking(move || {
                let agents = catalog.agents().unwrap_or_else(|error| {
                    tracing::warn!(%error, "session agent catalog unavailable; agent dispatch disabled");
                    Vec::new()
                });
                let agents = agents.into_iter()
                    .filter(|a| a.name != rupu_agent::builtin::SESSION_AGENT_NAME)
                    .map(|a| a.name).collect();
                let workflows = catalog.workflows().into_iter()
                    .filter(|w| w.parse_error.is_none())
                    .map(|w| w.id).collect();
                (agents, workflows)
            }).await.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())),
            None => (Vec::new(), Vec::new()),
        };
        spec.agent.dispatchable_agents = Some(agents);
        spec.agent.dispatchable_workflows = Some(workflows);
    }

    /// What the run `spec` may launch and where its children are recorded
    /// (W7 §3.4), and the connector cap its grant is narrowed by. A child's
    /// caps are what its parent may launch — in process the parent's own
    /// scope, across one the `--launch-*` link. `messaging_off` is the
    /// run's own (spec F1d D6), which its children inherit.
    fn launch_scope(
        &self,
        spec: &LaunchSpec,
        usage_root: Option<PathBuf>,
        messaging_off: bool,
        strict_approval: bool,
    ) -> (LaunchScope, Option<Vec<String>>) {
        let flow_dir = match &spec.origin {
            Origin::FlowLead { flow_dir, .. } | Origin::FlowUnit { flow_dir, .. } => {
                Some(flow_dir.clone())
            }
            _ => None,
        };
        let (cap, pool, flow, connector_cap, rollup_root) = match (&spec.origin, &spec.link) {
            (Origin::SubAgent { parent }, _) => {
                let p = &parent.identity.launch;
                (
                    Some((p.agents.clone(), p.workflows.clone())),
                    p.pool.clone(),
                    p.flow.clone(),
                    p.connector_cap.clone(),
                    p.rollup_root.clone(),
                )
            }
            (_, Some(link)) => (
                Some((link.agents.clone(), link.workflows.clone())),
                // A unit of a flow: the pool reached it as its parent's set.
                flow_dir.as_ref().map(|_| LaunchPool {
                    agents: link.agents.clone(),
                    workflows: link.workflows.clone(),
                }),
                flow_dir.clone(),
                link.actions.clone(),
                link.usage_root.clone(),
            ),
            (Origin::FlowLead { .. }, None) => (
                None,
                spec.services.flow_pool.clone(),
                flow_dir.clone(),
                None,
                None,
            ),
            _ => (None, None, flow_dir.clone(), None, None),
        };
        let agents = allowed(
            spec.agent.dispatchable_agents.as_deref(),
            pool.as_ref().map(|p| p.agents.as_slice()),
            cap.as_ref().map(|c| c.0.as_slice()),
        );
        let workflows = allowed(
            spec.agent.dispatchable_workflows.as_deref(),
            pool.as_ref().map(|p| p.workflows.as_slice()),
            cap.as_ref().map(|c| c.1.as_slice()),
        );
        let children_dir = match &spec.origin {
            Origin::FlowLead { flow_dir, .. } => Some(flow_dir.clone()),
            _ if spec.run_id.is_empty() => None,
            _ => Some(self.ctx.global.join("runs").join(&spec.run_id)),
        };
        (
            LaunchScope {
                agents,
                workflows,
                pool,
                connector_cap: None,
                // Set from the grant, once it is resolved.
                granted_connectors: Vec::new(),
                children_dir,
                usage_root,
                rollup_root,
                flow,
                messaging_off,
                strict_approval,
            },
            connector_cap,
        )
    }
}

/// What a run may launch (W7 §3.4): its own allowlist, its flow's pool when
/// it is in one (intersected when both are set), within the cap its parent
/// passed down. Neither declared nor in a flow = nothing.
fn allowed(
    declared: Option<&[String]>,
    pool: Option<&[String]>,
    cap: Option<&[String]>,
) -> Vec<String> {
    let mut out: Vec<String> = match (declared, pool) {
        (Some(d), Some(p)) => d.iter().filter(|a| p.contains(a)).cloned().collect(),
        (Some(d), None) => d.to_vec(),
        (None, Some(p)) => p.to_vec(),
        (None, None) => Vec::new(),
    };
    if let Some(c) = cap {
        out.retain(|a| c.contains(a));
    }
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|a| seen.insert(a.clone()));
    out
}

/// The system prompt a run of `agent` sends: the agent's, with the site's
/// `## Run target` section, then the run's skills section (spec §3.1): the
/// frozen one in [`Overrides::skill_section`] when the site has one.
pub fn system_prompt_for(
    agent: &rupu_agent::AgentSpec,
    overrides: &Overrides,
    skills: Option<&rupu_skills::ResolvedSkills>,
) -> String {
    let mut prompt = match overrides.system_prompt_suffix.as_deref() {
        Some(suffix) => format!("{}\n\n## Run target\n\n{suffix}", agent.system_prompt),
        None => agent.system_prompt.clone(),
    };
    let section = match &overrides.skill_section {
        Some(frozen) => (!frozen.is_empty()).then(|| frozen.clone()),
        None => skills.and_then(|s| s.prompt_section()),
    };
    if let Some(section) = section {
        prompt.push_str("\n\n");
        prompt.push_str(&section);
    }
    prompt
}

/// The skills a run of `agent` with `overrides` is given (spec §2.4): the
/// agent's keys and the launch's own, recorded with `launch_reason` (a
/// session's `--skill` entries are `Session`), resolved in one pass against
/// `dirs`. `None` when the run has none. Fails closed: a run never starts
/// without a skill it was given. Discovery reads directories and a preload
/// hashes files, so it runs on the blocking pool, and an fd exhaustion in a
/// wide fan-out is retried the way the agent's load is.
pub async fn resolve_agent_skills(
    dirs: &rupu_skills::LayerDirs,
    agent: &rupu_agent::AgentSpec,
    overrides: &Overrides,
    launch_reason: rupu_skills::SkillReason,
) -> Result<Option<Arc<rupu_skills::ResolvedSkills>>, AssembleError> {
    let agent_grants = agent.skills.clone().unwrap_or_default();
    let agent_preload = agent.preload_skills.clone().unwrap_or_default();
    let o = overrides;
    resolve_skill_requests(
        dirs,
        &agent.name,
        vec![
            (rupu_skills::SkillReason::Agent, agent_grants, agent_preload),
            (launch_reason, o.skills.clone(), o.preload_skills.clone()),
        ],
    )
    .await
}

/// Resolve `requests` (reason, grants, preload) in one pass against `dirs`
/// on the blocking pool, retrying an fd exhaustion under `label`. `None`
/// when nothing is requested (the layers are not even read) or nothing
/// resolved.
pub async fn resolve_skill_requests(
    dirs: &rupu_skills::LayerDirs,
    label: &str,
    requests: Vec<(rupu_skills::SkillReason, Vec<String>, Vec<String>)>,
) -> Result<Option<Arc<rupu_skills::ResolvedSkills>>, AssembleError> {
    if requests
        .iter()
        .all(|(_, g, p)| g.is_empty() && p.is_empty())
    {
        return Ok(None);
    }
    let requests = Arc::new(requests);
    let resolved = rupu_agent::fd_budget::retry_on_fd_exhaustion(
        label,
        &rupu_agent::fd_budget::Policy::default(),
        rupu_agent::fd_budget::grow,
        || {
            let (dirs, requests) = (dirs.clone(), Arc::clone(&requests));
            async move {
                tokio::task::spawn_blocking(move || resolve_run_skills(dirs, &requests[..]))
                    .await
                    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
            }
        },
    )
    .await?;
    Ok((!resolved.is_empty()).then(|| Arc::new(resolved)))
}

/// A session's frozen skill set (spec 2026-10-12 §5.1) as installed now in
/// `dirs`, the layers it was resolved in: the set (`None` when nothing in
/// it can be given) and the entries that can't be, for the turn to report
/// ([`rupu_agent::UserTurn::missing_skills`]). Fails only when the skills
/// directories can't be read.
pub async fn resolve_frozen_skills(
    dirs: &rupu_skills::LayerDirs,
    frozen: &[rupu_skills::FrozenSkill],
) -> Result<
    (
        Option<Arc<rupu_skills::ResolvedSkills>>,
        Vec<rupu_skills::MissingSkill>,
    ),
    AssembleError,
> {
    if frozen.is_empty() {
        return Ok((None, Vec::new()));
    }
    let (dirs, frozen) = (dirs.clone(), frozen.to_vec());
    let (resolved, missing) = tokio::task::spawn_blocking(move || {
        let catalog =
            rupu_skills::SkillCatalog::discover(&dirs).map_err(|e| AssembleError::Skills {
                source: e.into(),
                looked_in: dirs.clone(),
            })?;
        Ok::<_, AssembleError>(rupu_skills::resolve_frozen(&catalog, &frozen))
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))?;
    Ok(((!resolved.is_empty()).then(|| Arc::new(resolved)), missing))
}

/// An operator's invocations for a session turn (spec 2026-10-12 §5.2),
/// each entry resolved against `dirs`, the session's layers: any valid
/// installed skill, granted or not. `held` is the session's frozen set; one
/// resolved twice is returned once. A wildcard, an unknown or ambiguous
/// name, a name held from the other layer, or one invoked from both layers
/// fails the whole call.
pub async fn resolve_operator_skills(
    dirs: &rupu_skills::LayerDirs,
    held: &[rupu_skills::FrozenSkill],
    entries: &[String],
) -> Result<Vec<rupu_skills::FrozenSkill>, AssembleError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let (dirs, held, entries) = (dirs.clone(), held.to_vec(), entries.to_vec());
    tokio::task::spawn_blocking(move || {
        let failed = |source: rupu_agent::SkillCheckError| AssembleError::Skills {
            source,
            looked_in: dirs.clone(),
        };
        let catalog = rupu_skills::SkillCatalog::discover(&dirs).map_err(|e| failed(e.into()))?;
        let mut invoked: Vec<rupu_skills::FrozenSkill> = Vec::new();
        for entry in &entries {
            let f = rupu_skills::resolve_operator(&catalog, &held, entry)
                .map_err(|e| failed(e.into()))?;
            if invoked
                .iter()
                .any(|i| i.name == f.name && i.layer != f.layer)
            {
                let both = rupu_skills::ResolveError::BothLayers { name: f.name };
                return Err(failed(
                    rupu_skills::RunSkillsError::Resolve(vec![both]).into(),
                ));
            }
            if !invoked.contains(&f) {
                invoked.push(f);
            }
        }
        Ok(invoked)
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
}

/// The skills an operator's `prompt` invokes with leading `/skill` tokens
/// ([`rupu_skills::resolve_slash`]), resolved against `dirs` and `held` as
/// [`resolve_operator_skills`] resolves `--skill` entries, and the prompt
/// after them. A prompt that starts with no `/` reads no skills directory.
pub async fn resolve_slash_skills(
    dirs: &rupu_skills::LayerDirs,
    held: &[rupu_skills::FrozenSkill],
    prompt: &str,
) -> Result<rupu_skills::SlashTurn, AssembleError> {
    if !prompt.trim_start().starts_with('/') {
        return Ok(rupu_skills::SlashTurn {
            invoked: Vec::new(),
            prompt: prompt.to_owned(),
        });
    }
    let (dirs, held, prompt) = (dirs.clone(), held.to_vec(), prompt.to_owned());
    tokio::task::spawn_blocking(move || {
        let failed = |source: rupu_agent::SkillCheckError| AssembleError::Skills {
            source,
            looked_in: dirs.clone(),
        };
        let catalog = rupu_skills::SkillCatalog::discover(&dirs).map_err(|e| failed(e.into()))?;
        rupu_skills::resolve_slash(&catalog, &held, &prompt).map_err(|e| failed(e.into()))
    })
    .await
    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
}

/// Discover the layers and resolve `requests` against them (blocking IO).
fn resolve_run_skills(
    dirs: rupu_skills::LayerDirs,
    requests: &[(rupu_skills::SkillReason, Vec<String>, Vec<String>)],
) -> Result<rupu_skills::ResolvedSkills, AssembleError> {
    let failed = |source: rupu_agent::SkillCheckError| AssembleError::Skills {
        source,
        looked_in: dirs.clone(),
    };
    let catalog = rupu_skills::SkillCatalog::discover(&dirs).map_err(|e| failed(e.into()))?;
    let requests: Vec<rupu_skills::SkillRequest<'_>> = requests
        .iter()
        .map(|(reason, grants, preload)| rupu_skills::SkillRequest {
            reason: *reason,
            grants,
            preload,
        })
        .collect();
    rupu_skills::resolve_run_skills(&catalog, &requests).map_err(|e| failed(e.into()))
}

/// The agent's own `permissionMode`. An unreadable one can't lower a
/// ceiling: it caps the run at readonly rather than run it at the parent's
/// full mode.
fn declared_mode(agent: &rupu_agent::AgentSpec) -> Option<PermissionMode> {
    let word = agent.permission_mode.as_deref()?;
    match PermissionMode::parse(word) {
        Ok(mode) => Some(mode),
        Err(e) => {
            tracing::warn!(agent = %agent.name, error = %e, "capping the run at readonly");
            Some(PermissionMode::Readonly)
        }
    }
}

/// Both hooks, the ledger's first.
fn chain_usage(a: Option<OnUsageCallback>, b: Option<OnUsageCallback>) -> Option<OnUsageCallback> {
    match (a, b) {
        (Some(a), Some(b)) => Some(Arc::new(move |u: &rupu_agent::UsageTurn| {
            a(u);
            b(u);
        })),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod cyber_config_tests {
    use super::config_model_cyber;
    use rupu_providers::types::CyberAccessProgram;
    use std::collections::BTreeMap;

    fn providers(id: &str, cyber: Option<&str>) -> BTreeMap<String, rupu_config::ProviderConfig> {
        let mut m = BTreeMap::new();
        m.insert(
            "openai-codex".to_string(),
            rupu_config::ProviderConfig {
                models: vec![rupu_config::CustomModel {
                    id: id.to_string(),
                    cyber: cyber.map(str::to_string),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        m
    }

    #[test]
    fn reads_model_default_and_ignores_unknowns() {
        let p = providers("gpt-5.6-cyber", Some("daybreak_red"));
        assert_eq!(
            config_model_cyber(&p, "openai-codex", "gpt-5.6-cyber"),
            Some(CyberAccessProgram::DaybreakRed)
        );
        // Wrong model id, wrong provider, no entry → None.
        assert_eq!(config_model_cyber(&p, "openai-codex", "gpt-5"), None);
        assert_eq!(config_model_cyber(&p, "anthropic", "gpt-5.6-cyber"), None);
        // An invalid token is ignored (logged), not a panic.
        let bad = providers("gpt-5.6-cyber", Some("daybreak_rad"));
        assert_eq!(
            config_model_cyber(&bad, "openai-codex", "gpt-5.6-cyber"),
            None
        );
        // No cyber configured → None.
        let none = providers("gpt-5.6-cyber", None);
        assert_eq!(
            config_model_cyber(&none, "openai-codex", "gpt-5.6-cyber"),
            None
        );
    }
}

#[cfg(all(test, unix))]
mod managed_agent_tests {
    use super::*;

    #[test]
    fn inherited_session_stop_only_reaches_the_exact_unlinked_session_turn() {
        let session = Origin::SessionTurn {
            session_id: "session_one".into(),
            session_dir: PathBuf::from("/session_one"),
        };
        let upstream = tokio_util::sync::CancellationToken::new();
        let exact = owned_agent_stop_token(&session, false, Some(&upstream));
        let linked = owned_agent_stop_token(&session, true, Some(&upstream));
        let non_session = owned_agent_stop_token(&Origin::Standalone, false, Some(&upstream));
        upstream.cancel();
        assert!(exact.is_cancelled());
        assert!(!linked.is_cancelled());
        assert!(!non_session.is_cancelled());
        // Independent exact managed cancellation still applies to its own token.
        linked.cancel();
        assert!(linked.is_cancelled());
        assert!(!non_session.is_cancelled());
        let upstream = tokio_util::sync::CancellationToken::new();
        let exact = owned_agent_stop_token(&session, false, Some(&upstream));
        exact.cancel();
        assert!(!upstream.is_cancelled());
    }

    #[tokio::test]
    async fn agent_abort_and_cooperative_cancel_end_only_coordinator_after_inner_drop() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct InnerDrop {
            context: crate::managed_work::Context,
            owner: crate::managed_work::OwnerStamp,
            witnessed: Arc<AtomicBool>,
        }
        impl Drop for InnerDrop {
            fn drop(&mut self) {
                let still_running = self
                    .context
                    .lock_owner(&self.owner)
                    .is_ok_and(|guard| guard.state() == crate::managed_work::IntentState::Running);
                let lease_held = crate::managed_execution::ExecutionLease::claim(
                    &self.context.global_dir.join("runs"),
                    &self.owner.target,
                )
                .is_err();
                self.witnessed
                    .store(still_running && lease_held, Ordering::SeqCst);
            }
        }
        for abort in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let root = crate::managed_work::Context::activate(
                temp.path(),
                "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
            )
            .unwrap();
            let mut guard = root.begin("agent_run", "run_drop").unwrap();
            let stamp = guard.stamp().clone();
            let context = guard.context();
            guard.set_running(Some(std::process::id())).unwrap();
            drop(guard);
            let mut child = context.begin("tool_process", "child_independent").unwrap();
            let child_stamp = child.stamp().clone();
            child.set_running(Some(std::process::id())).unwrap();
            drop(child);
            let lease = crate::managed_execution::ExecutionLease::claim(
                &root.global_dir.join("runs"),
                "run_drop",
            )
            .unwrap();
            let cancel = tokio_util::sync::CancellationToken::new();
            let mut owned =
                ManagedAgentRun::new(context.clone(), stamp.clone(), cancel.clone()).unwrap();
            owned.finish_on_drop = false;
            let witnessed = Arc::new(AtomicBool::new(false));
            let evidence = InnerDrop {
                context: context.clone(),
                owner: stamp.clone(),
                witnessed: witnessed.clone(),
            };
            let entered = Arc::new(tokio::sync::Notify::new());
            let work_entered = entered.clone();
            let task = tokio::spawn(crate::managed_operation::run_existing(
                context,
                stamp.clone(),
                async move {
                    let _evidence = evidence;
                    work_entered.notify_one();
                    cancel.cancelled().await;
                    42
                },
                (owned, lease),
            ));
            entered.notified().await;
            if abort {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                root.request_cancel(&stamp).unwrap();
                assert_eq!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), task)
                        .await
                        .unwrap()
                        .unwrap(),
                    42
                );
            }
            assert!(witnessed.load(Ordering::SeqCst));
            let snapshot = root.snapshot(100).unwrap();
            assert_eq!(snapshot.total_unresolved, 1);
            assert_eq!(snapshot.entries[0].owner, child_stamp);
            let _released = crate::managed_execution::ExecutionLease::claim(
                &root.global_dir.join("runs"),
                "run_drop",
            )
            .unwrap();
        }
    }

    #[test]
    fn execution_claim_prevents_competing_publication_and_preserves_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            temp.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        let collection = context.global_dir.join("runs");
        let held = claim_agent_execution(&collection, "run_one").unwrap();
        let directory = collection.join("run_one");
        crate::managed_execution::write_owner(&directory, None).unwrap();
        let bytes = std::fs::read(directory.join(crate::managed_execution::FILE_NAME)).unwrap();
        assert!(claim_agent_execution(&collection, "run_one").is_err());
        assert_eq!(
            std::fs::read(directory.join(crate::managed_execution::FILE_NAME)).unwrap(),
            bytes
        );
        drop(held);
        let _next = claim_agent_execution(&collection, "run_one").unwrap();
        assert_eq!(
            managed_agent_predecessor(&context, &Origin::Standalone, "run_one", &directory)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn only_settled_round_with_same_live_flow_parent_can_continue() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            temp.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        let mut root = context.begin("agentiflow_run", "flow_one").unwrap();
        let parent = root.context();
        root.set_running(Some(std::process::id())).unwrap();
        drop(root);
        let mut first = parent.begin("agent_run", "run_lead").unwrap();
        let owner = first.stamp().clone();
        first.set_running(Some(std::process::id())).unwrap();
        drop(first);
        let directory = context.global_dir.join("runs/run_lead");
        crate::managed_execution::write_owner_within(&context.global_dir, &directory, Some(&owner))
            .unwrap();
        let origin = Origin::FlowLead {
            flow_id: "flow_one".into(),
            flow_dir: context.global_dir.join("agentiflows/flow_one"),
            messaging_off: false,
        };
        assert_eq!(
            managed_agent_predecessor(&parent, &origin, "run_lead", &directory)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        parent.finish(&owner, "execution_returned").unwrap();
        assert_eq!(
            managed_agent_predecessor(&parent, &origin, "run_lead", &directory).unwrap(),
            Some(owner)
        );
        assert!(
            managed_agent_predecessor(&parent, &Origin::Standalone, "run_lead", &directory)
                .is_err()
        );
        assert!(managed_agent_predecessor(&context, &origin, "run_lead", &directory).is_err());
    }

    #[test]
    fn rejected_unowned_duplicate_preserves_incumbent_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            temp.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        let mut admitted = context.begin("agent_run", "run_incumbent").unwrap();
        let owner = admitted.stamp().clone();
        admitted.set_running(Some(std::process::id())).unwrap();
        drop(admitted);
        let directory = context.global_dir.join("runs/run_incumbent");
        crate::managed_execution::write_owner_within(&context.global_dir, &directory, Some(&owner))
            .unwrap();
        let sidecar = directory.join(crate::managed_execution::FILE_NAME);
        let before = std::fs::read(&sidecar).unwrap();
        assert_eq!(
            validate_unowned_run_entry(&directory).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(sidecar).unwrap(), before);
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 1);
    }

    #[tokio::test]
    async fn exact_cancel_keeps_parent_live_and_ready_drop_records_no_execution() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            temp.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        let mut admission = context.begin("agent_run", "run_one").unwrap();
        let stamp = admission.stamp().clone();
        let child_context = admission.context();
        admission.set_running(Some(std::process::id())).unwrap();
        drop(admission);
        let upstream = tokio_util::sync::CancellationToken::new();
        let target = upstream.child_token();
        let owner = ManagedAgentRun::new(child_context, stamp.clone(), target.clone()).unwrap();
        context.request_cancel(&stamp).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), target.cancelled())
            .await
            .unwrap();
        assert!(!upstream.is_cancelled());
        drop(owner);
        assert_eq!(context.snapshot(100).unwrap().total_unresolved, 0);
    }
}

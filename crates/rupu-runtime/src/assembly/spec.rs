//! What a launch site says it wants ([`LaunchSpec`]).

use std::path::PathBuf;
use std::sync::Arc;

use rupu_agent::{AgentSpec, Hooks, StreamOpts, TurnCollector, UserTurn};
use rupu_tools::{
    CatalogPort, LaunchPool, Launcher, PermissionMode, Prompter, RunStatus, WorkflowGenerator,
};

use super::origin::Origin;

/// A launch: this agent, this origin, this identity, this prompt, in this
/// workspace. Everything else is derived by [`super::RunAssembler`].
pub struct LaunchSpec {
    pub agent: AgentSpec,
    pub origin: Origin,
    /// Allocated by the site (`run_<ulid>`, a sub-run id, a session turn id).
    pub run_id: String,
    pub transcript_path: PathBuf,
    /// The run's codename, minted by the site; `None` = unnamed.
    pub codename: Option<String>,
    pub prompt: UserTurn,
    pub workspace: WorkspaceBinding,
    /// The run's permission mode (already resolved from flag / agent /
    /// config by the site), or a child's ceiling — see `ceiling`.
    pub mode: PermissionMode,
    /// A parent's cap (D7): when set, the run's mode is
    /// `min(ceiling, the agent's own permissionMode)` and `mode` is ignored.
    pub ceiling: Option<PermissionMode>,
    /// The operator to ask, for an interactive run.
    pub prompter: Option<Arc<dyn Prompter>>,
    pub overrides: Overrides,
    pub stream: StreamOpts,
    /// Callbacks the site hangs on the run. An `on_usage` here is called in
    /// addition to the run's usage-ledger hook, never instead of it.
    pub hooks: Hooks,
    pub pause: Option<tokio_util::sync::CancellationToken>,
    pub services: LaunchServices,
    pub collectors: Vec<Arc<dyn TurnCollector>>,
    /// A process child's link to the run that launched it
    /// (`--launch-depth` & co., W7 D18): its depth, parent, ceiling, caps and
    /// usage root. `None` for a top-level run.
    pub link: Option<crate::argv::LaunchLink>,
}

/// The workspace a run acts in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceBinding {
    /// The workspace record id (`rupu_workspace::upsert`).
    pub id: String,
    pub path: PathBuf,
}

/// What a site overrides of the agent's own settings.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    /// Immutable session-own-turn ceiling; None preserves legacy grants.
    pub tool_ceiling: Option<Vec<String>>,
    /// Creation-frozen MCP names for ceiling validation, never tool grants.
    pub tool_ceiling_frozen_remote_names: Vec<String>,
    /// `--provider`.
    pub provider: Option<String>,
    /// `--model`. A model other than the agent's drops its model-specific
    /// pins ([`super::pins::PinRule`]).
    pub model: Option<String>,
    /// `rupu run --cyber`: the OpenAI Daybreak `cyber` access program for this
    /// run. Wins over the agent's `cyber:` frontmatter and a provider
    /// model-config default (precedence resolved in [`super::RunAssembler::assemble`]).
    pub cyber: Option<rupu_providers::types::CyberAccessProgram>,
    /// Appended to the agent's system prompt under `## Run target`.
    pub system_prompt_suffix: Option<String>,
    pub max_turns: Option<u32>,
    /// A placed unit's shipped skills: they stand in for the installed
    /// skills of the same layer and name.
    pub skill_overlay: Vec<rupu_skills::OverlaySkill>,
    /// `--findings-profile` / a step's `findings_profile:`; wins over
    /// `findings_default` and the agent's own.
    pub findings_profile: Option<rupu_coverage::FindingProfile>,
    /// A workflow's default `findings_profile:`.
    pub findings_default: Option<rupu_coverage::FindingProfile>,
    /// A workflow's `concerns:`, which wins over the agent's.
    pub concerns: Option<rupu_coverage::ConcernsBlock>,
    /// Limits a session already resolved (and may have learned from an
    /// overflow): used as they are, unless unresolved.
    pub limits: Option<rupu_providers::model_limits::ModelLimits>,
    /// The launch's own `skills:` entries (a workflow step's, or
    /// `rupu run --skill`), resolved beside the agent's with reason `launch`.
    pub skills: Vec<String>,
    /// The launch's own `preloadSkills:` entries.
    pub preload_skills: Vec<String>,
    /// `rupu run`'s own arguments with their effective values, recorded as
    /// `RunStart.launch_args` for `rupu run --continue`.
    pub launch_args: Vec<String>,
    /// The skills section a session's first turn rendered, sent as it is
    /// instead of one rendered from the run's skills, so every turn's
    /// system prompt is the same bytes. `Some("")` sends none.
    pub skill_section: Option<String>,
    /// `rupu run --no-messaging` / `--messaging-tool`: a placed unit's
    /// workflow `messaging:` switch. Off is [`super::OffReason::Launch`] (a
    /// cap on everything the run launches), tools are its messaging tools
    /// as `ambient:workflow_messaging`.
    pub messaging: rupu_tools::MessagingSwitch,
}

/// Services the site provides (they belong to the root run, not this one).
#[derive(Default)]
pub struct LaunchServices {
    /// Exact session turn Stop signal; ignored for other origins and children.
    pub active_run_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Explicit trusted owner handoff for in-process children, never inferred from a Bus path.
    pub work_queue_owner: Option<rupu_tools::work_queue::WorkOwnerBinding>,
    /// Exact Agentiflow lead round supplied by its launch site.
    pub work_queue_round: Option<u32>,
    /// Verified session/descendant approval channel; absent in legacy launches.
    pub authorizer: Option<Arc<dyn rupu_tools::approval::CallAuthorizer>>,
    /// Explicit tool snapshot for this launch only. Defaults to builtins.
    pub tool_catalog: rupu_tools::ToolCatalog,
    /// Durable identity from a session created with the bundled harness.
    /// False for legacy sessions, even if their custom agent used its name.
    pub builtin_session_harness: bool,
    /// Frozen session configuration; only meaningful for SessionTurn.
    pub session_orchestration: bool,
    /// Exact-turn read bindings; never inherited by spawned children.
    pub session_reads: Option<Arc<dyn rupu_tools::ports::SessionReadPort>>,
    /// The launcher behind `dispatch` / `join` (`rupu_launch::RunLauncher`),
    /// offered when the origin's defaults allow it.
    pub launcher: Option<Arc<dyn Launcher>>,
    /// What `workflows.generate` authors with.
    pub workflow_generator: Option<Arc<dyn WorkflowGenerator>>,
    /// The agentiflow pool an agentiflow lead runs inside: what it (and its
    /// in-process children) may launch.
    pub flow_pool: Option<LaunchPool>,
    /// The run's netflow sink, when the site built it already (a top-level
    /// run's sink exists before its SCM registry and provider). `None` = the
    /// assembler builds one for the run.
    pub netflow: Option<Arc<dyn rupu_netflow::FlowSink>>,
    /// The run's address on its agentiflow's board and mailboxes
    /// (`board.*`, `msg.send`): an agentiflow lead's or unit's, built by
    /// the flow. Per run: it holds the run's participant id and claims.
    pub message_bus: Option<Arc<rupu_fleet::Bus>>,
    /// The flow's live goals, coverage and budget (`goal.*`,
    /// `budget.status`): an agentiflow lead's.
    pub run_status: Option<Arc<dyn RunStatus>>,
    /// A catalog for this launch instead of the context's
    /// ([`super::AssemblyContext::catalog`]): an agentiflow lead reads the
    /// one rooted at its workspace.
    pub catalog: Option<Arc<dyn CatalogPort>>,
    /// The run's provider, when the site prepared it early
    /// ([`super::RunAssembler::prepare_provider`], with `netflow` as its
    /// sink). `None` = the assembler builds it.
    pub provider: Option<super::PreparedProvider>,
    /// The run's skills, when the site resolved them already
    /// ([`super::RunAssembler::resolve_skills`]): used instead of resolving
    /// the agent's and the launch's. An agentiflow lead resolves its own once
    /// per flow, so every round's system prompt is the same.
    pub skills: Option<Arc<rupu_skills::ResolvedSkills>>,
}

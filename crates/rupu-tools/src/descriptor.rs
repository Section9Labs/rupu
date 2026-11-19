//! What a tool *is*: its name, legacy aliases, the effect it has on the world
//! and the services it needs. Every [`crate::Tool`] returns one
//! [`ToolDescriptor`]; permission ([`crate::permission::PermissionPolicy`])
//! is a pure function of the descriptor's [`Effect`] and the run's mode, and
//! never reads a tool's name.
//!
//! Spec: `docs/superpowers/specs/2026-10-07-rupu-tool-and-launch-architecture/W1-tool-catalog-and-permissions.md`.

use serde::Serialize;
use serde_json::Value;

/// What a tool does to the world. Exactly one per tool.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Observes only: files, ledgers, catalogs, status. (`read_file`, `grep`,
    /// `findings.query`)
    Read,
    /// Writes rupu's own run bookkeeping, never the user's workspace or the
    /// outside world. (`findings.report`, `coverage.mark`, `board.post`,
    /// `msg.send`)
    Record,
    /// Mutates the workspace or runs arbitrary code. (`write_file`,
    /// `edit_file`, `bash`)
    Write,
    /// Acts on a system outside this machine. (`scm.prs.create`,
    /// `issues.comment`, `github.workflows_dispatch`)
    External,
    /// Starts another run or a model call. The child inherits a permission
    /// ceiling. (`dispatch`, `workflows.generate`)
    Spawn,
}

impl Effect {
    /// The wire word (`read`, `record`, …), as serialized.
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Read => "read",
            Effect::Record => "record",
            Effect::Write => "write",
            Effect::External => "external",
            Effect::Spawn => "spawn",
        }
    }
}

/// A service a tool reads from the run. W3 introduces the `ToolServices`
/// struct that carries them; W1 declares the enum so descriptors are final.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    /// The launcher behind `dispatch` / `join`: every child kind.
    Launcher,
    Scm,
    Findings,
    /// An active engagement profile set: what `assets.mark` validates an
    /// asset's kind and depth against.
    Engagement,
    Coverage,
    MessageBus,
    WorkQueue,
    RunStatus,
    Catalog,
    WorkflowGenerator,
    Netflow,
    /// The skills a run was granted (`skills.load`).
    Skills,
    /// Bounded readers bound to exactly one root session turn.
    SessionContext,
    ProjectNotes,
    ProjectNoteRead,
    SessionWorkflows,
    RunInspection,
    RunNetflows,
}

impl Service {
    /// The wire word (`launcher`, `message_bus`, …), as serialized.
    pub fn as_str(self) -> &'static str {
        match self {
            Service::Launcher => "launcher",
            Service::Scm => "scm",
            Service::Findings => "findings",
            Service::Engagement => "engagement",
            Service::Coverage => "coverage",
            Service::MessageBus => "message_bus",
            Service::WorkQueue => "work_queue",
            Service::RunStatus => "run_status",
            Service::Catalog => "catalog",
            Service::WorkflowGenerator => "workflow_generator",
            Service::Netflow => "netflow",
            Service::Skills => "skills",
            Service::SessionContext => "session_context",
            Service::ProjectNotes => "project_notes",
            Service::ProjectNoteRead => "project_note_read",
            Service::SessionWorkflows => "session_workflows",
            Service::RunInspection => "run_inspection",
            Service::RunNetflows => "run_netflows",
        }
    }
}

/// Where a legacy alias is accepted.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AliasScope {
    /// Accepted wherever the tool is offered.
    #[default]
    Everywhere,
    /// Accepted only for an agent loaded inside an agentiflow lead. The one
    /// case is `coverage.status`: agentiflow's goal-coverage tool used that
    /// name before it became `goal.coverage`, and outside a lead the name is
    /// the ledger tool's canonical one.
    FlowLead,
}

/// A legacy name a tool still answers to.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Alias {
    pub name: &'static str,
    pub scope: AliasScope,
}

impl Alias {
    /// An alias accepted wherever the tool is offered.
    pub const fn any(name: &'static str) -> Self {
        Self {
            name,
            scope: AliasScope::Everywhere,
        }
    }

    /// An alias accepted only inside an agentiflow lead.
    pub const fn flow_lead(name: &'static str) -> Self {
        Self {
            name,
            scope: AliasScope::FlowLead,
        }
    }
}

/// One tool's declaration. Static data: a tool's identity never depends on
/// the run it is offered to.
#[derive(Debug)]
pub struct ToolDescriptor {
    /// Canonical name the model sees: `namespace.verb` (`findings.report`), or
    /// an unqualified core fs/shell name (`bash`, `read_file`, …).
    pub name: &'static str,
    /// Legacy names, accepted forever in `tools:` and in model calls.
    pub aliases: &'static [Alias],
    pub effect: Effect,
    /// Services the tool can't run without. A grant offers the tool only in
    /// a run that provides all of them.
    pub needs: &'static [Service],
    /// Services the tool feeds when the run has them and does without
    /// otherwise (`read_file` emits coverage touches, `bash` reports flows to
    /// netflow). Never a reason to withhold the tool.
    pub uses: &'static [Service],
    /// Whether `*` in a `tools:` list grants this tool. `false` for the
    /// authority tools — the ones that let one agent direct others
    /// (`board.directive`, `board.retract`): those are granted only by their
    /// exact name, an alias, their own `ns.*`, or an origin / ambient grant,
    /// so authority is always a deliberate, readable act in the agent file
    /// (D22).
    pub wildcard: bool,
    pub description: &'static str,
    /// The input JSON Schema. A tool whose schema depends on its run (the
    /// findings profile picks `findings.report`'s) overrides
    /// [`crate::Tool::input_schema`]; this is then its default.
    pub input_schema: fn() -> Value,
}

impl ToolDescriptor {
    /// True when `name` is this tool's canonical name or one of its aliases
    /// (any scope).
    pub fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.aliases.iter().any(|a| a.name == name)
    }

    /// True for the unqualified core fs/shell tools (D11).
    pub fn is_core(&self) -> bool {
        crate::catalog::CORE_NAMES.contains(&self.name)
    }

    /// True for a connector tool: one that acts through an SCM/issue
    /// tracker (`needs` includes [`Service::Scm`]). A step's `actions:`
    /// narrows these and nothing else.
    pub fn is_connector(&self) -> bool {
        self.needs.contains(&Service::Scm)
    }

    /// The tool's namespace: `core` for the core fs/shell tools, the first
    /// segment of a `namespace.verb` name (`scm` for `scm.prs.create`), and
    /// `None` for the unqualified launch pair (`dispatch`, `join`).
    pub fn namespace(&self) -> Option<&'static str> {
        if self.is_core() {
            return Some("core");
        }
        self.name.split_once('.').map(|(ns, _)| ns)
    }

    /// True when an `action:` workflow step may call this tool: not a core
    /// tool, not a `Spawn`, and needing only the services an action step
    /// provides ([`ACTION_SERVICES`]). An action step has no agent, so it
    /// can't start one; and it has no `concerns:` catalog, no engagement and
    /// no launcher, so a tool needing one of those would always fail.
    pub fn is_action_eligible(&self) -> bool {
        !self.is_core()
            && self.effect != Effect::Spawn
            && self.needs.iter().all(|s| ACTION_SERVICES.contains(s))
    }
}

/// The services an `action:` workflow step provides its tool: the run's SCM
/// registry and the findings ledger of its workspace.
pub const ACTION_SERVICES: &[Service] = &[Service::Scm, Service::Findings];

//! rupu-orchestrator — workflow YAML parser + linear runner.
//!
//! A workflow is a YAML file declaring a list of `steps:`, each
//! pointing at an agent with a prompt template and an `actions:`
//! allowlist that narrows only the CONNECTOR (MCP catalog) subset of
//! the agent's tool grant for that step — builtins (`bash`,
//! `read_file`, …) are unaffected (validated against the MCP tool
//! catalog and enforced in `step_factory.rs`). The runner executes
//! steps in order; the previous step's output is available as
//! `{{ steps.<id>.output }}` in the next step's prompt template
//! (rendered with minijinja).

pub mod archived_transcripts;
pub mod catalog;
pub mod cleanup;
pub mod codenames;
pub mod cron_schedule;
pub mod cron_triggers;
pub mod event_match;
pub mod event_vocab;
pub mod execution_observation;
pub mod executor;
pub mod generate;
pub mod recovery;
pub mod run_step;
pub mod runner;
pub mod runs;
pub mod step_factory;
pub mod templates;
#[doc(hidden)]
pub mod testing;
pub mod transcript_paths;
pub mod usage_index;
pub mod usage_ledger;
pub mod usage_summary;
pub mod webhook_origin;
pub mod workflow;
pub mod workflow_runtime;

pub use catalog::{list_workflow_summaries, load_workflow, FsCatalog, WorkflowSummary};
pub use event_match::event_matches;
pub use event_vocab::{
    annotate_event_payload, candidate_event_ids, derived_event_ids, matching_event_id,
    matching_event_id_from_candidates,
};
pub use generate::{
    generate_definition, pick_default_gen_model, GenKind, GenerateError, GenerateOutcome,
    GenerateRequest,
};
pub use recovery::{AttemptPlan, PlanCounts, RecoveryPlans, StepPlan};
pub use runner::{
    read_final_assistant_text, resolve_inputs, run_workflow, AwaitingInfo, Finding, ItemResult,
    OrchestratorRunOpts, OrchestratorRunResult, PauseReason, PausedStep, ResumeState,
    RunWorkflowError, StepFactory, StepLaunch, StepRequest, StepResult, UnitCoverage, UnitDispatch,
    UnitDispatcher, UnitFailure, UnitOutcome, WorkspaceConflict, WorkspaceDelta,
};
pub use runs::{
    ApprovalDecision, ApprovalError, FindingRecord, GateDecision, GateVerdict, ItemResultRecord,
    RunRecord, RunStatus, RunStore, RunStoreError, RunnerClaim, RunnerFinish, RunnerGuard,
    StepKind, StepResultRecord, UnitCheckpoint, AGENT_RUN_PREFIX,
};
pub use step_factory::DefaultStepFactory;
pub use templates::{
    pr_event_context, render_step_prompt, render_when_expression, LoopInfo, RenderError,
    StepContext, StepOutput, SubResult,
};
pub use workflow::{
    author_allowed, gate_timeout_action, is_approval_gate, workflow_edges,
    workflow_has_explicit_edges, Approval, AuthorScope, Autoflow, AutoflowClaim, AutoflowClaimKey,
    AutoflowEntity, AutoflowIssueState, AutoflowOutcomeRef, AutoflowSelector, AutoflowWorkspace,
    AutoflowWorkspaceStrategy, ContractFormat, Contracts, DraftFilter, InputDef, InputType,
    NotifyAction, Panel, PanelGate, Severity, SkipAction, Step, StepContract, SubStep,
    TimeoutAction, Trigger, TriggerKind, Workflow, WorkflowDefaults, WorkflowOutputContract,
    WorkflowParseError,
};
pub use workflow_runtime::{
    LauncherFactory, WorkflowLauncherInputs, WorkflowRuntime, WorkflowRuntimeError,
    WorkflowRuntimeInputs,
};

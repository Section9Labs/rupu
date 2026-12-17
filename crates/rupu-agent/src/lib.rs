//! rupu-agent — agent file format + agent loop + permission resolver.
//!
//! This crate is the integration point between `rupu-providers` (LLM
//! clients), `rupu-tools` (the six tools), and `rupu-transcript` (event
//! schema + JSONL writer). The agent loop sends messages to the
//! provider, dispatches tool calls, applies permission gating, and
//! streams events into the transcript.
//!
//! Agent files are markdown with YAML frontmatter (Okesu/Claude
//! convention). See [`spec::AgentSpec`].

pub mod builtin;

// Continue an interrupted agent run from its transcript (recover-on-interrupt).
pub mod continuation;
// Pre-turn collector pipeline: TurnCollector port + data-never-authority
// injection wrapper (agentiflows plan 1, Part B).
pub mod collector;
// Open-file limit management + agent-run admission pacing.
pub mod fd_budget;
// implemented in Task 3
pub mod loader;
// A session turn's message with the operator's invoked skills.
pub mod operator_skills;
// Classifies every reply and provider error into an outcome (response-outcomes plan 2).
pub mod outcome;
// implemented in Task 4
pub mod permission;
// Task 3 (transcript fidelity plan 1): reconstructs the exact provider
// conversation from a v2 transcript — the inverse of the runner's emission
// contract.
pub mod replay;
// The recovery ladder: policy table, per-run state and the HopBuilder port (response-outcomes plan 2).
pub mod recovery;
// implemented in Task 5/7
pub mod runner;
// The run's tool grant, resolved at assembly (W2/W3).
pub mod grant;
// Puts a conversation's loaded skills back after a compaction.
pub mod skills_reattach;
// implemented in Task 2
pub mod spec;
// implemented in Task 6
pub mod tool_registry;

pub use collector::{
    Cadence, CollectorPipeline, CommandCollector, Delivered, InjectedMessage, Injection,
    InjectionKind, TurnCollector, TurnContext,
};
pub use fd_budget::load_agent_admitted;
pub use loader::{
    check_agent_files, check_agent_skills, find_agent, find_agent_tolerant, load_agent,
    load_agent_in, load_agents, AgentFileCheck, AgentLayer, AgentLoadError, SkillCatalogCache,
    SkillCheckError,
};
pub use operator_skills::operator_turn;
pub use permission::{resolve_mode, PermissionPrompt};
pub use recovery::{Hop, HopBuilder, RecoveryOpts};
pub use runner::{
    compact_messages, compact_messages_tracked, record_unstarted_run, run_agent, run_agent_full,
    run_agent_with_limits, AgentPins, AgentRunOpts, CompactionBudget, CompactionCaps,
    CompactionError, CompactionOutcome, Hooks, LoadedSkill, MockProvider, OnStreamEventCallback,
    OnToolCallCallback, OnUsageCallback, OperatorLoad, RunConcerns, RunError, RunExit, RunResult,
    ScriptedTurn, StreamOpts, UnstartedRun, UsageKind, UsageTurn, UserTurn,
};
pub use rupu_providers::types::StopReason;
pub use skills_reattach::{reattach_block, Reattach, Reattached};
pub use spec::{AgentSpec, AgentSpecParseError};
pub use tool_registry::ToolRegistry;

/// Explicitly prepared project context and its transcript provenance.
pub mod project_notes;

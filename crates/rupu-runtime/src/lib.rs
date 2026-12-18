pub mod account_status;
pub mod accounts;
pub mod admission;
pub mod argv;
mod artifacts;
pub mod assembly;
mod autoflow_history;
mod backend;
pub mod children;
pub mod continuation_options;
pub mod credential_manifest;
pub mod file_cache;
pub mod findings_opts;
pub mod hop_builder;
pub mod managed_execution;
pub mod managed_operation;
pub mod managed_subprocess;
pub mod managed_work;
pub mod model_limits;
pub mod net_capture;
pub mod netflow;
pub mod provider_factory;
pub mod retention;
pub mod retention_lease;
mod run_envelope;
pub mod services;
#[cfg(unix)]
pub mod session_approvals;
pub mod session_mcp;
pub mod session_reads;
pub mod session_settings;
pub mod sessions;
pub mod spawn;
pub mod standalone_run_metadata;
pub mod usage_ledger;
mod wake;
mod worker;

pub use admission::{Admission, JobPermit, MemoryProbe, SystemMemoryProbe};
pub use artifacts::{ArtifactKind, ArtifactManifest, ArtifactRef};
pub use assembly::{run_agent, AssembleError, LaunchSpec, Origin, RunAssembler};
pub use autoflow_history::{
    AutoflowCycleEvent, AutoflowCycleEventKind, AutoflowCycleMode, AutoflowCycleRecord,
    AutoflowHistoryEventRecord, AutoflowHistoryStore, AutoflowHistoryStoreError,
};
pub use backend::{ExecutionBackend, PreparedRun, RunResult, RunResultStatus};
pub use provider_factory::{
    build_for_provider, build_for_provider_with_config, build_provider_from_credential,
    FactoryError, ProviderConfig,
};
pub use run_envelope::{
    AutoflowEnvelope, ExecutionRequest, RepoBinding, RunContext, RunCorrelation, RunEnvelope,
    RunKind, RunTrigger, RunTriggerSource, WorkerRequest, WorkflowBinding,
};
pub use wake::{
    WakeEnqueueRequest, WakeEntity, WakeEntityKind, WakeEvent, WakeRecord, WakeSource, WakeStore,
    WakeStoreError,
};
pub use worker::{WorkerCapabilities, WorkerKind, WorkerRecord};

pub mod session_cancel;
pub mod session_commands;
pub mod session_orchestration;
pub mod session_pending_cancel;
pub mod session_persistence;
pub mod session_readiness;
pub mod session_skill_preset;
pub mod session_worker_lease;

/// Strict approval policy retained by session-linked workflows.
pub mod strict_approval;

/// Local exact installed definition and independent execution project binding.
#[cfg(unix)]
pub mod exact_agent;

/// Frozen, explicitly selected next-turn project context.
pub mod session_notes;

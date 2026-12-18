//! Persistent run state.
//!
//! Each `run_workflow` invocation writes a per-run directory under
//! `<global>/runs/<run-id>/` so completed and in-flight runs can be
//! inspected after the fact (and, in a follow-up PR, paused mid-run
//! at an approval gate and resumed later).
//!
//! Layout:
//! ```text
//! <global>/runs/<run-id>/
//!   ├── run.json           # RunRecord — status, inputs, event, timestamps, awaiting_*
//!   ├── run_envelope.json  # RunEnvelope — portable execution request snapshot
//!   ├── artifact_manifest.json # ArtifactManifest — portable output inventory
//!   ├── workflow.yaml      # snapshot of the workflow body at run start
//!   └── step_results.jsonl # one StepResultRecord per completed step (append-only)
//! ```
//!
//! The directory is created when the run starts; `run.json` and the
//! step-results log are updated atomically via a tmp-file rename so a
//! crash in the middle of a write leaves the previous coherent state
//! on disk rather than a half-written record.
//!
//! `step_results.jsonl` is append-only — each completed step is one
//! line. Skipped steps and fan-out steps both produce one line; the
//! per-item rows for fan-out are nested inside the line's JSON.

use crate::runner::{ItemResult, StepResult};
use crate::workflow::TimeoutAction;
use chrono::{DateTime, Utc};
use rupu_providers::types::Message;
use rupu_runtime::file_cache::{FileCache, FileCacheError};
use rupu_runtime::{ArtifactManifest, RunEnvelope};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Top-level status of a workflow run, persisted in `run.json`.
///
/// State machine (PR 1 coverage in **bold**):
/// - **`Pending`** → **`Running`** when the first step starts.
/// - **`Running`** → **`Completed`** when the last step finishes
///   without error.
/// - **`Running`** → **`Failed`** when a step errors and
///   `continue_on_error` is not set.
/// - `Running` → `AwaitingApproval` (PR 2) when the runner reaches
///   an `approval: required` step.
/// - `AwaitingApproval` → `Running` (PR 2) on `rupu workflow approve`.
/// - `AwaitingApproval` → `Rejected` (PR 2) on `rupu workflow reject`.
/// - `Pending`/`Running` → `Cancelled` on `rupu workflow cancel` (or
///   the web/CP cancel control): a deliberate operator stop, distinct
///   from `Failed` (a run that errored on its own).
/// - `Running` → `Paused` on an operator-requested pause (distinct
///   from `Cancelled`: a paused run is expected to `resume` later
///   from its checkpoint rather than being abandoned). `Paused` is
///   **not** terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    #[default]
    Pending,
    Running,
    Completed,
    Failed,
    AwaitingApproval,
    Rejected,
    Cancelled,
    Paused,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
            Self::Paused => "paused",
        }
    }

    /// True when no further state transitions are expected. Used by
    /// `rupu workflow runs` to bucket terminal vs in-flight rows.
    /// `Paused` is deliberately excluded: a paused run is expected to
    /// resume.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Rejected | Self::Cancelled
        )
    }
}

/// Identity + bookkeeping for one run. Persisted as `run.json`.
///
/// Forward-compatibility note: PR 2 will populate `awaiting_step_id`
/// and `approval_prompt` when the run pauses; PR 1 leaves them empty.
/// Adding new optional fields is non-breaking thanks to serde
/// defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    /// `run_<ULID>` — same shape as the per-step `run_id`s the agent
    /// runtime emits, but distinct (this one is the *workflow* run).
    pub id: String,
    /// Workflow name (filename stem).
    pub workflow_name: String,
    /// Human-readable status. Drives the CLI summary view.
    pub status: RunStatus,
    /// Resolved inputs (post `--input` parsing + defaults).
    pub inputs: std::collections::BTreeMap<String, String>,
    /// Verbatim vendor JSON for event-triggered runs; `None` for
    /// manual / cron runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<serde_json::Value>,
    /// Workspace this run was bound to. Used by the CLI to surface
    /// "this run was for project X".
    pub workspace_id: String,
    /// Filesystem path of the workspace at run-start.
    pub workspace_path: PathBuf,
    /// Directory where each step's transcript JSONL is written.
    pub transcript_dir: PathBuf,
    pub started_at: DateTime<Utc>,
    /// Set when the run reaches a terminal state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    /// Crew codename (`adjective-noun`) minted for this run. Absent on legacy runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codename: Option<String>,
    /// The customer this run ran under, recorded at launch — tri-state
    /// (`rupu_transcript::recorded`): `None` = the key is absent (a run
    /// recorded before customers existed), `Some(None)` = recorded "no
    /// customer" (written as `null`), `Some(Some(slug))` = that customer.
    #[serde(
        default,
        deserialize_with = "rupu_transcript::recorded::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub customer: rupu_transcript::RecordedField,
    /// Engagement profile ids the run was launched under
    /// (`rupu workflow run --engagement-profile`), as selected. Recorded at
    /// launch so every resume — `workflow resume`, `workflow approve`, and
    /// the `cp serve` resume worker — re-resolves the same active set
    /// instead of falling back to the native `code` path. Empty = no
    /// engagement, which is also what every `run.json` written before this
    /// field existed reads as.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub engagement_profiles: Vec<String>,
    /// Set in `Failed` status; the runner's error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// The typed cause behind `error_message`, when the run failed on a
    /// classified response outcome (a refusal, a provider error the
    /// recovery ladder could not route around, ...). Absent otherwise and
    /// on every record written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<rupu_transcript::OutcomeRecord>,
    /// Every approval gate currently parked on this run (Phase 2, spec §7).
    /// A DAG can reach several gates on independent concurrent paths in a
    /// single batch-park wave (see `run_scheduler`'s doc); this is the
    /// CANONICAL set. Empty for a fresh/legacy record (including every
    /// `run.json` written before this field existed — `#[serde(default)]`
    /// gives `[]` on load) and for a run that isn't currently awaiting
    /// approval at all.
    ///
    /// `awaiting_step_id` / `approval_prompt` / `awaiting_since` /
    /// `expires_at` below are kept as DERIVED COMPAT fields, mirroring
    /// this set's FIRST element (`None`s when the set is empty) —
    /// [`RunRecord::sync_awaiting_compat`] is the single place that does
    /// this mirroring; every writer of `awaiting` must call it
    /// immediately after mutating the set. They are never deleted: 40+
    /// read sites across `rupu-cli`/`rupu-cp` depend on them and are
    /// Task 5b-2's to migrate to the set, not this task's. A legacy
    /// on-disk record — `awaiting: []` but `awaiting_step_id: Some(_)` —
    /// is normalized into a one-element set on demand by
    /// [`RunRecord::awaiting_gates`] rather than by a load-time rewrite,
    /// so an old `run.json` a caller merely READS (never mutates) round-
    /// trips byte-for-byte with its legacy shape intact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub awaiting: Vec<AwaitingGate>,
    /// Gates decided since they parked whose decision no runner has applied
    /// yet. A decision moves its gate out of `awaiting` into this list
    /// under the run lock ([`RunStore::approve_gate`] /
    /// [`RunStore::reject_gate`] and the CP's `request_resume_*`); the one
    /// runner executing the run applies every entry and drops the ones it
    /// applied when it parks or finishes ([`RunStore::finish_runner`]).
    /// Recorded while a runner is executing, an entry is picked up by that
    /// runner — a decision never starts a second one
    /// ([`RunStore::claim_runner`]). A legacy single-cursor run records
    /// only approvals here; its reject still finalizes the run directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_decisions: Vec<GateDecision>,
    /// id of the step the run is paused at, if any. DERIVED COMPAT — see
    /// `awaiting` above; authoritative only for a legacy record where
    /// `awaiting` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_step_id: Option<String>,
    /// Rendered approval prompt the operator sees. DERIVED COMPAT — see
    /// `awaiting` above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_prompt: Option<String>,
    /// When the run paused for approval. Set alongside
    /// `awaiting_step_id`. Used as the anchor for `expires_at`.
    /// DERIVED COMPAT — see `awaiting` above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_since: Option<DateTime<Utc>>,
    /// When the pending approval expires. `None` when the awaited
    /// step has no `timeout_seconds:` set. After this instant, an
    /// approve/reject attempt will fail and `rupu workflow runs`
    /// surfaces the run as expired (status flipped to `Failed`
    /// with `error_message` set on first observation). DERIVED COMPAT —
    /// see `awaiting` above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Stable text reference to the issue this run targets, when
    /// applicable. Format: `<tracker>:<project>/issues/<number>`
    /// (e.g. `github:Section9Labs/rupu/issues/42`). Stored as a
    /// string rather than a typed `IssueRef` so `runs.rs` stays
    /// independent of `rupu-scm`. The CLI's `rupu workflow runs
    /// --issue <ref>` filter compares against this verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_ref: Option<String>,
    /// Full pre-fetched issue JSON, when applicable. Persisted so
    /// the resume path (`rupu workflow approve <run-id>`) can
    /// rebind `{{issue.*}}` without making another network call to
    /// the issue tracker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<serde_json::Value>,
    /// When this run is a sub-agent dispatch, the parent run's id.
    /// `None` for top-level workflow runs. Sub-runs persist under
    /// the parent's directory at
    /// `<runs>/<parent_run_id>/sub/<sub_run_id>/` and don't appear
    /// in `rupu workflow runs` output by default.
    /// See `docs/superpowers/specs/2026-05-08-rupu-sub-agent-dispatch-design.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    /// Concrete execution backend used for this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_id: Option<String>,
    /// Worker identity that executed this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// Path to the persisted artifact manifest for this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_manifest_path: Option<PathBuf>,
    /// PID of the local process currently executing this run, when the
    /// run is actively owned by a foreground CLI / serve worker on this
    /// machine. Cleared once the run reaches a terminal or paused state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_pid: Option<u32>,
    /// Source wake id when this run came from the durable wake queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_wake_id: Option<String>,
    /// Id of the step currently executing, when the run is in-flight.
    /// Used by foreground attach/render paths so they can begin
    /// tailing the step transcript before `step_results.jsonl` gets a
    /// completed record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_step_id: Option<String>,
    /// Workflow-step shape for the currently executing step. Optional
    /// for back-compat with older `run.json` files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_step_kind: Option<StepKind>,
    /// Agent assigned to the currently executing step, when the step
    /// uses a single named agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_step_agent: Option<String>,
    /// Transcript path for the currently executing step. Present for
    /// linear steps and any other step kinds that expose a single live
    /// transcript stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_step_transcript_path: Option<PathBuf>,
    /// When a web/delegated approval flipped the run back to `Running`
    /// and asked a background worker (not the approving request) to
    /// resume it. Acts as the "pending resume" marker that
    /// [`RunStore::list_pending_resume`] scans for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_requested_at: Option<DateTime<Utc>>,
    /// When a worker most recently claimed this run for resume. Paired
    /// with `resume_claimed_by` to form a time-bounded lease
    /// ([`RunStore::RESUME_LEASE`]); a stale lease is reclaimable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_claimed_at: Option<DateTime<Utc>>,
    /// Identity of the worker holding the current resume lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_claimed_by: Option<String>,
    /// Permission mode the operator chose when approving a delegated
    /// resume (`ask` / `bypass` / `readonly`). Set alongside
    /// `resume_requested_at` by [`RunStore::request_resume_approval`];
    /// the worker that picks the run up reads this to re-enter
    /// `run_workflow` in the requested mode. `None` when no mode was
    /// specified (or an invalid one was supplied). Cleared by
    /// [`RunStore::clear_resume`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_mode: Option<String>,
    /// The SPECIFIC gate this marker targets, on a multi-gate
    /// `AwaitingApproval` run (Task 5b-2b-i correctness fix, spec §7). Set
    /// alongside `resume_requested_at`/`resume_mode` by
    /// [`RunStore::request_resume_approval`] whenever the caller named a
    /// gate explicitly (`gate_id: Some(_)`); `None` for a legacy/sole-gate
    /// marker. This is the ONLY channel the marker itself carries the
    /// target gate through to the background resume worker — reordering
    /// `awaiting` so `awaiting_step_id` names the target (which
    /// `request_resume_approval` also does) is NOT sufficient on its own:
    /// `awaiting_step_id` is mutable state that a second concurrent
    /// approve request can reorder again before this marker is consumed,
    /// so the worker must read the target gate off the MARKER, not off
    /// live record state. The worker passes `--gate <id>` to `workflow
    /// approve` when this is `Some`, and omits it (sole-gate back-compat)
    /// when `None`. Cleared by [`RunStore::clear_resume`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_gate_id: Option<String>,
    /// The actor who requested this delegated resume (ISSUES.md I-82) — set
    /// alongside `resume_requested_at`/`resume_mode`/`resume_gate_id` by
    /// [`RunStore::request_resume_approval`] from its `approver` argument
    /// (e.g. `"web"` for a CP web approve). The marker is the only channel
    /// that carries a web-initiated approve's true identity across the
    /// process boundary to the background resume worker: unlike
    /// `approve_gate` (whose caller re-enters `run_workflow` in the SAME
    /// process, so the actor never leaves scope), `request_resume_approval`
    /// is marker-only — the actual gate decision is recorded later, in a
    /// DIFFERENT process, when the resume worker spawns `rupu workflow
    /// approve --approver <this value>`. Without this field that spawn had
    /// no way to recover the original actor and fell back to re-deriving
    /// `whoami::username()` (the identity of whatever account runs `cp
    /// serve`), losing the real "web" (or future per-user) identity.
    /// Cleared by [`RunStore::clear_resume`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_approver: Option<String>,
    /// When the gate sweep last asked the resume worker for a runner for
    /// gate decisions recorded on this run that no runner was applying
    /// ([`RunStore::request_runner_for_stranded_decisions`]). The marker
    /// that request sets is consumed at the worker's spawn, so this is the
    /// one durable trace of the attempt: the next re-request waits a
    /// [`RunStore::RESUME_LEASE`] from the later of this and the newest
    /// decision — at most one spawned runner per lease per stranded run,
    /// however long the config stays broken. Never cleared: once the
    /// decisions are applied it is moot, and a decision recorded later is
    /// newer than it. `None` for every record that was never re-requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_rerequested_at: Option<DateTime<Utc>>,
    /// Cleanup-pending marker (I-35): set by [`RunStore::reject_gate`]'s
    /// explicit-reject branch whenever it finalizes the run `Rejected`,
    /// naming the gate whose `on_reject` chain still needs to run. Mirrors
    /// `resume_requested_at`'s marker-and-sweep shape for the reject side:
    /// a caller that ran the chain synchronously itself (the CLI `reject`
    /// command, and — by re-entering the CLI — the SSH/tunnel host
    /// connectors) clears this marker immediately after; a caller with no
    /// workflow runtime of its own (CP web, `LocalHostConnector` /
    /// `HttpHostConnector`, the `rupu-app` desktop executor, and
    /// `RunStore::cancel` on an `AwaitingApproval` run — all of which
    /// bottom out in this same `reject_gate` call) leaves it set, and the
    /// `cp serve` gate sweep picks it up via
    /// [`RunStore::list_reject_cleanup_pending`], runs
    /// `build_reject_cleanup_opts` + `run_reject_cleanup`, and clears it on
    /// success via [`RunStore::clear_reject_cleanup`]. See
    /// [`RejectCleanupMarker`] for the field contract. NOT set on the
    /// `on_timeout: reject` auto-expiry branch inside `reject_gate` (that
    /// path is already covered — the CLI's `via: "timeout"` handling and
    /// the sweep's own proactive `expire_gate_if_overdue` arm both run the
    /// chain synchronously without needing a marker) — except that the
    /// sweep sets it itself when that chain cannot be built (a config
    /// that does not parse), having recorded the gate's rejected row on
    /// its own, so its `Rejected` arm retries the chain on a later tick
    /// (`run_reject_cleanup` writes no second row for a gate result
    /// already on disk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_cleanup_pending: Option<RejectCleanupMarker>,
    /// The effective permission mode (`ask` / `bypass` / `readonly`) this
    /// run was launched with, persisted once at fresh-run creation
    /// (ISSUES.md I-24). Read by `rebuild_opts_from_disk`
    /// (`crates/rupu-cli/src/resume.rs`) as the fallback under
    /// `resume_mode` when rebuilding the runtime for an `on_reject`
    /// cleanup chain or an approve-resume — without this, a run launched
    /// `--mode readonly` had no persisted trace of that mode, so its
    /// cleanup chain silently fell back to `ask` (which permits Write
    /// tools), a privilege escalation across a mode boundary. `None` for
    /// every `run.json` written before this field existed
    /// (`#[serde(default)]` on load) and for any construction path that
    /// doesn't track a single mode string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// The `## Run target` text appended to every step's system prompt
    /// (`rupu workflow run --target`, an autoflow's target), persisted at
    /// launch so a resume rebuilds the same prompts (W3, R8). `None` = no
    /// target, and every record written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_suffix: Option<String>,
    /// Final assistant text for an agent run (set by `rupu run`); `None` for
    /// workflow runs and older records. Carried by the mirror so a remotely
    /// dispatched unit's output is retrievable centrally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_output: Option<String>,
    /// Task 4 (spec §3): bounded-loop checkpoint — loop name → the
    /// current/last iteration index `run_loop_node` reached. Written at
    /// each iteration boundary (before the recursive per-iteration call,
    /// so a resume sees the iteration that was IN FLIGHT, not the last
    /// one that fully finished) and on convergence/exhaustion (the FINAL
    /// iteration). On resume: a loop name present here whose super-node
    /// result (`"loop:<name>"`) is NOT yet in `step_results.jsonl` was
    /// in-flight — re-enter at this recorded iteration rather than at
    /// `0`. A loop whose super-node result IS already persisted has
    /// converged (or exhausted-with-`on_max: proceed`) and is never
    /// re-entered, regardless of what's recorded here. Empty for every
    /// run with no `loops:` block and for every `run.json` written
    /// before this field existed (`#[serde(default)]` restores `{}` on
    /// load) — a loop-free run's `run.json` is byte-identical.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub loop_progress: std::collections::BTreeMap<String, u32>,
}

/// One parked approval gate (Phase 2, spec §7). An element of
/// `RunRecord.awaiting` — see that field's doc for the additive-model
/// contract (canonical set + derived-compat legacy fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitingGate {
    pub step_id: String,
    /// Rendered approval prompt for this specific gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// When this gate parked. All gates parked in the same batch-park
    /// wave (`run_scheduler`) share the same instant — the run paused
    /// once, even though several independent paths hit a gate.
    pub since: DateTime<Utc>,
    /// When this gate's approval expires. `None` when its step has no
    /// `timeout_seconds:` set. Independent per gate — two concurrent
    /// gates may have different timeouts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

/// A gate decision recorded on a run but not yet applied by a runner — an
/// element of `RunRecord.gate_decisions`. Gate decisions are path-scoped
/// (spec §7): approving a gate releases only its own path; rejecting it
/// prunes only what is reachable solely through it and runs its
/// `on_reject` chain. Sibling gates stay parked and approvable either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateDecision {
    pub step_id: String,
    pub verdict: GateVerdict,
    /// `"human"` for an operator's decision, `"timeout"` for the gate's own
    /// `on_timeout:` policy — persisted into the gate's decision output.
    pub via: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver: Option<String>,
    /// The rejection reason; `None` for an approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub decided_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Approved,
    Rejected,
}

impl GateVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

/// Field contract for [`RunRecord::reject_cleanup_pending`] (I-35). See
/// that field's doc for the full set-by / cleared-by / matched-by story.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectCleanupMarker {
    /// The gate step whose `on_reject` chain needs to run.
    pub step_id: String,
    /// The reject/cancel reason, threaded verbatim into
    /// `run_reject_cleanup`'s `reason` argument (and from there into the
    /// gate's persisted rejected `StepResult`).
    pub reason: String,
    /// Decision provenance (spec §3.1) — always `"human"` today, since
    /// this marker is only ever set from `reject_gate`'s explicit-reject
    /// branch (see the field doc on `RunRecord`). Kept as a field rather
    /// than hardcoded so a future caller with a different provenance
    /// doesn't have to widen the marker shape.
    pub via: String,
    /// I-36: the rejecting caller's identity (`reject_gate`'s `approver`
    /// argument — an OS username for the CLI, `"web"` for the CP HTTP
    /// handler). `#[serde(default)]` so a marker persisted before this
    /// field existed still deserializes (as `None`) instead of failing the
    /// whole record read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver: Option<String>,
    /// When the marker was recorded — informational only today (no
    /// lease/staleness semantics like `resume_claimed_at`'s, since
    /// `run_reject_cleanup` is idempotent-on-retry: the chain always
    /// operates on an already-terminal `Rejected` run).
    pub requested_at: DateTime<Utc>,
}

impl RunRecord {
    /// The transcript of a standalone agent run (`agent:<name>`), which
    /// `rupu run` writes as `<transcript_dir>/<run id>.jsonl`. `None` for a
    /// workflow run, whose transcripts are its steps'.
    pub fn agent_run_transcript(&self) -> Option<PathBuf> {
        self.workflow_name
            .starts_with(AGENT_RUN_PREFIX)
            .then(|| self.transcript_dir.join(format!("{}.jsonl", self.id)))
    }

    /// The canonical awaiting-set, normalizing a legacy on-disk shape
    /// (empty `awaiting`, but `awaiting_step_id: Some(_)` — every
    /// `run.json` written before this field existed, and any record a
    /// single-gate code path still populates only the derived-compat
    /// fields on) into a one-element set built from those compat
    /// fields. For a modern record (`awaiting` non-empty) returns it
    /// verbatim — the compat fields are NEVER authoritative once the
    /// set itself is populated.
    ///
    /// This is a read-only accessor — it does not mutate or persist
    /// anything. A caller that's about to MUTATE the set should start
    /// from this (so a legacy record gets upgraded in memory before the
    /// mutation), then call [`Self::sync_awaiting_compat`] afterwards.
    pub fn awaiting_gates(&self) -> Vec<AwaitingGate> {
        if !self.awaiting.is_empty() {
            return self.awaiting.clone();
        }
        let Some(step_id) = self.awaiting_step_id.clone() else {
            return Vec::new();
        };
        vec![AwaitingGate {
            step_id,
            prompt: self.approval_prompt.clone(),
            since: self.awaiting_since.unwrap_or(self.started_at),
            expires_at: self.expires_at,
        }]
    }

    /// Re-derive `awaiting_step_id` / `approval_prompt` / `awaiting_since`
    /// / `expires_at` from `self.awaiting`'s FIRST element (`None`s when
    /// the set is empty). Every writer of `self.awaiting` MUST call this
    /// immediately after mutating it — it is the single place that keeps
    /// the derived-compat fields in sync with the canonical set, per
    /// `awaiting`'s own field doc.
    pub fn sync_awaiting_compat(&mut self) {
        match self.awaiting.first() {
            Some(g) => {
                self.awaiting_step_id = Some(g.step_id.clone());
                self.approval_prompt = g.prompt.clone();
                self.awaiting_since = Some(g.since);
                self.expires_at = g.expires_at;
            }
            None => {
                self.awaiting_step_id = None;
                self.approval_prompt = None;
                self.awaiting_since = None;
                self.expires_at = None;
            }
        }
    }

    /// Drop the pending-resume marker
    /// ([`RunStore::list_pending_resume`]): `resume_requested_at` and the
    /// mode, gate and approver it carries. The claim (`resume_claimed_at`
    /// / `resume_claimed_by`) is the lease of the worker holding it, and is
    /// left alone.
    pub fn clear_resume_marker(&mut self) {
        self.resume_requested_at = None;
        self.resume_mode = None;
        self.resume_gate_id = None;
        self.resume_approver = None;
    }

    /// The recorded, not-yet-applied decision on gate `step_id`, if any.
    pub fn pending_decision(&self, step_id: &str) -> Option<&GateDecision> {
        self.gate_decisions.iter().find(|d| d.step_id == step_id)
    }

    /// The recorded decision an approve/reject would decide again:
    /// `gate_id`'s, or — with no gate named, none parked, and exactly one
    /// decided — that one (a re-issued `rupu workflow approve <run>` after
    /// its sole gate's approval was recorded but not yet applied).
    fn targeted_decision(&self, gate_id: Option<&str>) -> Option<GateDecision> {
        match gate_id {
            Some(id) => self.pending_decision(id).cloned(),
            None if self.awaiting_gates().is_empty() && self.gate_decisions.len() == 1 => {
                self.gate_decisions.first().cloned()
            }
            None => None,
        }
    }

    /// Move `decision`'s gate out of the parked set into
    /// [`gate_decisions`](Self::gate_decisions). The run stays
    /// `AwaitingApproval` while any other gate is parked and is `Running`
    /// once none is — a runner applies the decision either way.
    fn record_gate_decision(&mut self, decision: GateDecision) {
        let mut gates = self.awaiting_gates();
        gates.retain(|g| g.step_id != decision.step_id);
        self.awaiting = gates;
        self.status = if self.awaiting.is_empty() {
            RunStatus::Running
        } else {
            RunStatus::AwaitingApproval
        };
        self.gate_decisions.push(decision);
        self.sync_awaiting_compat();
    }

    /// How this run came to exist: `"manual"` | `"cron"` | `"event"`.
    ///
    /// Lives here, beside the fields it reads, because both `rupu-cp` (run
    /// lists, dashboard cycle grouping) and `rupu-cli` (`rupu run list`)
    /// classify runs this way and MUST agree — separate copies would drift.
    ///
    /// Deliberately NOT an enum. `workflow::TriggerKind` in this crate is
    /// already the manual/cron/event taxonomy (for a workflow YAML's
    /// `trigger:` block), and `rupu_runtime::RunTrigger` is a third
    /// trigger-shaped type. A fourth would be noise: the only consumers want
    /// the wire string.
    ///
    /// Precedence is event-before-wake and is load-bearing: an
    /// event-triggered run may also carry a `source_wake_id`, and flipping
    /// the order would silently re-bucket those runs.
    pub fn trigger_str(&self) -> &'static str {
        if self.event.is_some() {
            "event"
        } else if self.source_wake_id.is_some() {
            "cron"
        } else {
            "manual"
        }
    }
}

/// Workflow-step shape, persisted alongside the result so the
/// printer can dispatch on it without re-inferring from items+findings.
/// Older `step_results.jsonl` records lack this field; serde defaults
/// missing values to [`StepKind::Linear`] (the inference matches what
/// the line-stream printer used pre-PR-B for any record without `items`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    #[default]
    Linear,
    ForEach,
    Parallel,
    Panel,
    Branch,
    /// `run:` deterministic command node (Bench Plan 0). A `run:` step
    /// that also carries `for_each:` is still a `Run` node — the fan-out
    /// is an attribute of it, not a separate kind.
    Run,
    /// `split:` orchestration node — fans control flow into N named
    /// targets (no `wait:`/merge semantics of its own; each target is a
    /// normal node with its own inbound edge). Distinct from [`Self::Branch`]
    /// (a conditional then/else fork): a split always takes every arm.
    /// Added in Task 5b-2b-ii; before this, a live split node persisted
    /// `kind: Branch` (see `runner.rs`'s split-resolution sites) purely to
    /// avoid rippling this enum's exhaustive matches while split was
    /// test-only. A legacy on-disk `StepResult` with `kind: "branch"` for
    /// what was actually a split node still deserializes fine — it just
    /// renders with the branch glyph, exactly as it always has.
    Split,
    /// `join:` orchestration node (a barrier/merge reconverge). Persists
    /// the join's own `StepResult` (winners' outputs gathered into
    /// `items`/`output`) under its own kind rather than reusing
    /// [`Self::Branch`]. Mirrors [`Self::Split`]'s history exactly: before
    /// this variant existed, a live join node persisted `kind: Branch`
    /// (see `runner.rs`'s join-resolution sites in `drain_joins`) to avoid
    /// rippling this enum's exhaustive matches while join was still
    /// test-only. A legacy on-disk `StepResult` with `kind: "branch"` for
    /// what was actually a join node still deserializes fine — it just
    /// renders with the branch glyph, exactly as it always has.
    Join,
    /// Bounded-loop super-node (`"loop:<name>"`, spec §2b-§2e) — the
    /// synthetic node the scheduler dispatches to `run_loop_node`'s
    /// bounded iteration driver instead of `run_node`. Phase 3: before
    /// this variant existed, the loop super-node's own persisted
    /// `StepResult` (and its `StepStarted` event) carried `kind: Split` —
    /// a leftover from when loop execution was built directly on top of
    /// the split machinery's already-live inline-resolution code path,
    /// not a deliberate reuse the way `Split`/`Join` briefly reused
    /// `Branch`. That mislabeled a loop as a `split` in the CLI
    /// transcript/live-view and any other `StepKind` consumer. A REAL
    /// `split:` node is unaffected — it still persists [`Self::Split`],
    /// unchanged. A legacy on-disk `StepResult` with `kind: "split"` for
    /// what was actually a loop super-node still deserializes fine as
    /// [`Self::Split`] — it just renders with the split glyph, exactly as
    /// it always has. Completes the orchestration-node-render consistency
    /// arc started by `Split`/`Join`: split, join, and loop now all
    /// render as themselves.
    Loop,
    Action,
    ApprovalGate,
    /// I-39: catches any `kind` string this binary doesn't recognize —
    /// forward-compat for an OLDER binary reading a `step_results.jsonl`
    /// row a NEWER binary wrote with a `StepKind` variant that didn't exist
    /// yet when this binary was built. Must stay LAST: serde's
    /// `#[serde(other)]` is only valid on the final variant of an
    /// externally-tagged enum. Before this variant existed, an unrecognized
    /// `kind` string failed the WHOLE row's deserialization, and every
    /// reader (`RunStore::read_step_results` chief among them, since it's
    /// the one that feeds template context on resume) silently
    /// `filter_map`s a failed row away — so a prior step's `output` was
    /// lost wholesale on resume with an older binary, not just its kind
    /// label. Every OTHER field on the row (`output`, `step_id`, `success`,
    /// ...) still deserializes normally under this variant — only the kind
    /// label is downgraded, not the data. Every `match` on `StepKind` must
    /// handle this arm without panicking; printer/graph dispatch falls back
    /// to the generic linear rendering.
    #[serde(other)]
    Unknown,
}

/// One entry in `step_results.jsonl`. Mirrors [`StepResult`] but with
/// types that round-trip through serde cleanly. We keep the runtime
/// `StepResult` and this on-disk record separate so internal types
/// (e.g. `serde_json::Value` for `item`) can change shape without
/// breaking the persisted format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResultRecord {
    pub step_id: String,
    pub run_id: String,
    pub transcript_path: PathBuf,
    /// Final assistant text (or JSON aggregate for fan-out).
    pub output: String,
    pub success: bool,
    pub skipped: bool,
    pub rendered_prompt: String,
    /// Workflow-step shape. Drives line-stream printer dispatch
    /// (linear / for_each / parallel / panel). Defaults to
    /// `Linear` on read for back-compat with pre-PR-B records.
    #[serde(default)]
    pub kind: StepKind,
    /// Per-unit records for fan-out steps. Empty for linear steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ItemResultRecord>,
    /// Aggregated panel findings. Empty for non-panel steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<FindingRecord>,
    /// Iteration count for panel `gate:` loops. `0` for non-panel
    /// steps and panel steps without a gate.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub iterations: u32,
    /// `true` when the panel step's gate cleared (or no gate). True
    /// for non-panel steps.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub resolved: bool,
    pub finished_at: DateTime<Utc>,
    /// Task 4 (spec §3): which bounded-loop iteration produced this
    /// record — mirrors [`crate::runner::StepResult::loop_iteration`].
    /// Absent (not `null`) for every non-loop step and for every record
    /// written before this field existed, so a legacy/loop-free
    /// `step_results.jsonl` round-trips byte-for-byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_iteration: Option<u32>,
    /// Process outcome for a `run:` step. Absent (not null) for every
    /// other kind and for records written before `run:` existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_outcome: Option<RunOutcome>,
    /// Host that executed this step. Absent for local steps and for every
    /// record written before the field existed (mirrors `UnitCheckpoint::host`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Codename of the singleton member that ran this step. `None` for fan-out/panel/parallel steps (instances live on `items`) and legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codename: Option<String>,
    /// Why a failed step failed, when the run went on anyway
    /// (`continue_on_error`). Absent on success and on legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The typed cause behind `error`, when it was a classified response
    /// outcome. Absent otherwise and on legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<rupu_transcript::OutcomeRecord>,
    /// When the step's (latest) attempt started — the moment its
    /// `StepStarted` was emitted, so `finished_at - started_at` is the
    /// span the run page draws. Absent for a step that never started
    /// (skipped) and on records written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
}

/// Captured process outcome for a `run:` step. `None` for every other
/// step kind, so a `step_results.jsonl` written before `run:` existed
/// round-trips byte-for-byte (same approach as `loop_iteration`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunOutcome {
    /// stdout parsed per the step's `parse:` mode. `Value::String` for
    /// `parse: raw`.
    #[serde(default)]
    pub parsed: serde_json::Value,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub duration_ms: u64,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}
fn is_true(b: &bool) -> bool {
    *b
}
fn default_true() -> bool {
    true
}

/// Persisted form of a [`crate::runner::Finding`]. Severity is
/// stringified so the on-disk format is stable across enum
/// variant additions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindingRecord {
    pub source: String,
    pub severity: String,
    pub title: String,
    pub body: String,
    /// Codename of the agent instance that emitted this finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codename: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemResultRecord {
    pub index: usize,
    pub item: serde_json::Value,
    pub sub_id: String,
    pub rendered_prompt: String,
    pub run_id: String,
    pub transcript_path: PathBuf,
    pub output: String,
    pub success: bool,
    /// Mirrors `runner::ItemResult::is_fixer` -- see that field's doc
    /// comment. Round-trips through both `From` impls below so a fixer
    /// item reconstructed for a resumed run's template context is
    /// excluded from `results`/`sub_results` the same way a freshly
    /// dispatched one is.
    ///
    /// `#[serde(default)]` so an older `step_results.jsonl` still
    /// deserializes. Note the one case that default gets *wrong*: fixer
    /// items were persisted for a short window before this field was
    /// added, and those records deserialize as `false`, so resuming such
    /// a run leaks the fixer's output back into a downstream step's
    /// `{{ steps.<panel>.results }}`. That window is entirely within this
    /// feature's own development -- no released build ever wrote such a
    /// record -- so the gap is recorded here rather than migrated. Do not
    /// restate it as "impossible": it is merely unreachable in practice.
    #[serde(default)]
    pub is_fixer: bool,
    /// Codename of the agent instance that ran this unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codename: Option<String>,
    /// Why this unit failed. Absent on success and on legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The typed cause behind `error`, when it was a classified response
    /// outcome. Absent otherwise and on legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<rupu_transcript::OutcomeRecord>,
}

/// One durable per-unit checkpoint for a fan-out (`for_each`) step,
/// appended to `unit_checkpoints.jsonl` the moment a unit's agent run
/// finishes (success or failure). On `rupu workflow resume` the
/// successful checkpoints are replayed from disk instead of being
/// re-dispatched, so a partially-completed fan-out step only re-runs
/// the units that didn't already succeed.
///
/// `index` is the unit's 0-based position in the rendered `for_each`
/// list. The list is deterministic on resume (it reads the same file
/// / inputs), so the index is a stable key across runs. If the
/// rendered list length differs from what was checkpointed the runner
/// falls back to re-running every unit (it logs a warning rather than
/// trusting a stale index).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitCheckpoint {
    pub step_id: String,
    pub index: usize,
    pub item: serde_json::Value,
    pub run_id: String,
    pub transcript_path: PathBuf,
    pub output: String,
    pub success: bool,
    pub finished_at: DateTime<Utc>,
    /// Host that executed this unit. `None` = local (same host as the
    /// orchestrator). `Some(name)` = a remote fleet host placed by a
    /// `distribute:` step. Absent in checkpoints written before this field
    /// was added; serde default restores `None` on read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Codename of the agent instance that ran this unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codename: Option<String>,
    /// Why this unit failed. Absent on success and on legacy checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The typed cause behind `error`, when it was a classified response
    /// outcome. Absent otherwise and on legacy checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<rupu_transcript::OutcomeRecord>,
}

/// One agent-attempt ledger row, appended to `attempts.jsonl` at the
/// moment an agent run *starts* (not when it finishes — that is what
/// makes the ledger useful for an interrupted run). On resume the
/// ledger is read to find the most recent attempt for a step / unit /
/// sub-run so its transcript can be continued instead of restarted.
///
/// `unit_index` is the 0-based position inside a `for_each` fan-out and
/// `sub_id` names a panel/parallel sub-step; both are `None` for a plain
/// linear step. `continued_from` is the `agent_run_id` of the attempt
/// this one picks up from, when it is a continuation. `host` is `None`
/// for a local attempt, `Some(name)` for a remote fleet host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// Ledger row schema version.
    pub v: u32,
    pub step_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_id: Option<String>,
    pub agent_run_id: String,
    pub transcript_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continued_from: Option<String>,
    pub started_at: DateTime<Utc>,
}

impl From<&StepResult> for StepResultRecord {
    fn from(sr: &StepResult) -> Self {
        Self {
            run_outcome: None,
            step_id: sr.step_id.clone(),
            run_id: sr.run_id.clone(),
            transcript_path: sr.transcript_path.clone(),
            output: sr.output.clone(),
            success: sr.success,
            skipped: sr.skipped,
            rendered_prompt: sr.rendered_prompt.clone(),
            kind: sr.kind,
            items: sr.items.iter().map(ItemResultRecord::from).collect(),
            findings: sr
                .findings
                .iter()
                .map(|f| FindingRecord {
                    source: f.source.clone(),
                    severity: f.severity.as_str().to_string(),
                    title: f.title.clone(),
                    body: f.body.clone(),
                    codename: f.codename.clone(),
                })
                .collect(),
            iterations: sr.iterations,
            resolved: sr.resolved,
            finished_at: Utc::now(),
            loop_iteration: sr.loop_iteration,
            host: sr.host.clone(),
            codename: sr.codename.clone(),
            error: sr.error.clone(),
            cause: sr.cause.as_deref().cloned(),
            started_at: sr.started_at,
        }
    }
}

impl From<&ItemResult> for ItemResultRecord {
    fn from(i: &ItemResult) -> Self {
        Self {
            index: i.index,
            item: i.item.clone(),
            sub_id: i.sub_id.clone(),
            rendered_prompt: i.rendered_prompt.clone(),
            run_id: i.run_id.clone(),
            transcript_path: i.transcript_path.clone(),
            output: i.output.clone(),
            success: i.success,
            is_fixer: i.is_fixer,
            codename: i.codename.clone(),
            error: i.error.clone(),
            cause: i.cause.clone(),
        }
    }
}

impl From<&StepResultRecord> for StepResult {
    fn from(rec: &StepResultRecord) -> Self {
        Self {
            run_outcome: None,
            step_id: rec.step_id.clone(),
            rendered_prompt: rec.rendered_prompt.clone(),
            run_id: rec.run_id.clone(),
            transcript_path: rec.transcript_path.clone(),
            output: rec.output.clone(),
            success: rec.success,
            skipped: rec.skipped,
            kind: rec.kind,
            items: rec.items.iter().map(ItemResult::from).collect(),
            findings: rec
                .findings
                .iter()
                .map(|f| crate::runner::Finding {
                    source: f.source.clone(),
                    severity: crate::workflow::Severity::parse_lossy(&f.severity),
                    title: f.title.clone(),
                    body: f.body.clone(),
                    codename: f.codename.clone(),
                })
                .collect(),
            iterations: rec.iterations,
            resolved: rec.resolved,
            loop_iteration: rec.loop_iteration,
            host: rec.host.clone(),
            codename: rec.codename.clone(),
            error: rec.error.clone(),
            cause: rec.cause.clone().map(Box::new),
            started_at: rec.started_at,
        }
    }
}

impl From<&ItemResultRecord> for ItemResult {
    fn from(rec: &ItemResultRecord) -> Self {
        Self {
            index: rec.index,
            item: rec.item.clone(),
            sub_id: rec.sub_id.clone(),
            rendered_prompt: rec.rendered_prompt.clone(),
            run_id: rec.run_id.clone(),
            transcript_path: rec.transcript_path.clone(),
            output: rec.output.clone(),
            success: rec.success,
            is_fixer: rec.is_fixer,
            codename: rec.codename.clone(),
            error: rec.error.clone(),
            cause: rec.cause.clone(),
        }
    }
}

#[derive(Debug, Error)]
pub enum RunStoreError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("run `{0}` not found")]
    NotFound(String),
    /// A run with the supplied id already exists. Surfaced when
    /// triggered runs (cron, polled events, webhooks) use deterministic
    /// run-ids: the duplicate dispatch is the *expected* behavior on
    /// re-delivery; the caller should log + skip, not panic.
    #[error("run `{0}` already exists")]
    AlreadyExists(String),
    #[error("run `{0}` is not in a terminal state (cancel it first)")]
    NotTerminal(String),
    /// A [`RunStore::blocking`] task did not complete: it panicked, or the
    /// runtime cancelled it at shutdown.
    #[error("run store task failed: {0}")]
    TaskFailed(String),
}

/// A transcript some part of a run wrote to (live usage ledger discovery,
/// spec 2026-09-29 §4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownTranscript {
    /// [`rupu_transcript::transcript_key`] of `path` — the same identity
    /// usage-ledger rows are keyed by.
    pub key: String,
    /// Step id the transcript belongs to; `None` for a dispatched child.
    pub step_id: Option<String>,
    pub path: PathBuf,
    /// The fleet host that ran the transcript's agent, when the line that
    /// named it says so (`unit_started.host`, a step result's `host`, an
    /// item's `host`); `None` = local or not stated. A placed LINEAR step's
    /// transcript arrives via `step_working`, which carries no host — its
    /// placement is on the step's `step_started` line, see
    /// [`placed_step_from_event_line`].
    pub host: Option<String>,
}

fn known(path: PathBuf, step_id: Option<String>, host: Option<String>) -> Option<KnownTranscript> {
    let key = rupu_transcript::transcript_key(&path)?;
    Some(KnownTranscript {
        key,
        step_id,
        path,
        host,
    })
}

/// A JSON object's non-empty string `host`, if any.
fn host_of(o: &serde_json::Value) -> Option<String> {
    o.get("host")
        .and_then(|h| h.as_str())
        .filter(|h| !h.is_empty())
        .map(str::to_string)
}

/// The transcript a single `events.jsonl` line names, if any
/// (`step_working` with a path, `unit_started`, `dispatch_started`).
/// Parsed leniently as JSON rather than as the typed `Event`, so a newer
/// writer's extra variants never break discovery. A dispatch child has no
/// step id of its own (`step_id: None`).
pub fn known_transcript_from_event_line(line: &str) -> Option<KnownTranscript> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let ty = v.get("type")?.as_str()?;
    if !matches!(ty, "step_working" | "unit_started" | "dispatch_started") {
        return None;
    }
    // A process child (`agent` / `workflow`, W7) is charged to the root's
    // ledger by rows that name its transcripts; only an in-process sub-agent
    // is known by its event alone. (A stopped process child may never have
    // written a transcript at all.)
    if ty == "dispatch_started"
        && v.get("kind").and_then(|k| k.as_str()).unwrap_or("subagent") != "subagent"
    {
        return None;
    }
    let path = PathBuf::from(v.get("transcript_path")?.as_str()?);
    let step = if ty == "dispatch_started" {
        None
    } else {
        v.get("step_id")
            .and_then(|s| s.as_str())
            .map(str::to_string)
    };
    known(path, step, host_of(&v))
}

/// `(step_id, host)` when a single `events.jsonl` line is a `step_started`
/// that placed the step on a fleet host. Every transcript of that step ran
/// there — including a linear step's, which `step_working` names without a
/// host. Parsed leniently, like [`known_transcript_from_event_line`].
pub fn placed_step_from_event_line(line: &str) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("type")?.as_str()? != "step_started" {
        return None;
    }
    let step_id = v.get("step_id")?.as_str()?.to_string();
    Some((step_id, host_of(&v)?))
}

/// Transcripts a single `step_results.jsonl` line names: the step's own
/// plus every fan-out item's, all labelled with the step id. Parsed
/// leniently as JSON (like [`known_transcript_from_event_line`]) — only
/// `step_id`, `transcript_path`, `host` and `items[].{transcript_path,host}`
/// are read — so a newer writer's record shape never drops a step or its
/// items from discovery. An item without its own `host` inherits the step's
/// (a step that ran on a host ran its items there). A line that isn't a JSON
/// object with a string `step_id` yields nothing.
pub fn known_transcripts_from_step_result_line(line: &str) -> Vec<KnownTranscript> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return Vec::new();
    };
    let Some(step_id) = v.get("step_id").and_then(|s| s.as_str()) else {
        return Vec::new();
    };
    let path_of = |o: &serde_json::Value| {
        o.get("transcript_path")
            .and_then(|p| p.as_str())
            .map(PathBuf::from)
    };
    let step_host = host_of(&v);
    let mut out = Vec::new();
    if let Some(p) = path_of(&v) {
        out.extend(known(p, Some(step_id.to_string()), step_host.clone()));
    }
    for item in v
        .get("items")
        .and_then(|i| i.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(p) = path_of(item) {
            let host = host_of(item).or_else(|| step_host.clone());
            out.extend(known(p, Some(step_id.to_string()), host));
        }
    }
    out
}

/// What [`RunStore::clear_resume_if_marked_at`] did to a run's resume
/// marker and claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeGiveBack {
    /// The marker was still the one the spawner read: it and the claim are
    /// cleared.
    Cleared,
    /// Only the claim was given back: the spawner took no marker as its
    /// own, or the one it read was replaced or consumed since, and whatever
    /// marker the run holds stays for the resume worker.
    ClaimReleased,
    /// The run is cancelled on disk: its marker and claim are left as they
    /// are.
    Cancelled,
}

/// One step's entry in `paused_seeds.json`.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StoredSeed {
    Full {
        seed_messages: Vec<Message>,
        #[serde(default)]
        loaded_skills: Vec<rupu_agent::LoadedSkill>,
    },
    /// What a binary that kept no loaded skills wrote: the bare messages.
    Bare(Vec<Message>),
}

/// Filesystem-backed run store. One root directory; one
/// sub-directory per run. The store is stateless — every method
/// reads/writes from disk, so concurrent CLIs sharing the same
/// `<global>/runs/` see each other's updates. (`run.json` parses are
/// reused across calls only while a fresh `stat` shows the file
/// unchanged — see [`read_record`].)
pub struct RunStore {
    pub root: PathBuf,
}

/// Defensive ceiling on [`RunStore::sub_run_ids_recursive`]'s descent,
/// independent of `rupu-tools::MAX_LAUNCH_DEPTH` (currently 5,
/// the real ceiling on how deep an actual dispatch tree can ever grow —
/// this crate has no dependency on `rupu-tools` and must not gain one
/// just for a constant). This exists purely so a hand-edited or
/// symlink-produced `sub/` directory tree can never make that walk
/// recurse without bound; it is deliberately far more generous than any
/// real dispatch tree should ever reach.
const MAX_SUB_RUN_RECURSION_DEPTH: u32 = 64;

/// How long [`RunStore::lock_run_json`] waits for `run.json.lock`.
const RUN_JSON_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Run directories a runner in THIS process is executing right now.
/// `runner_pid` names the process, which cannot tell two runners of one
/// process apart; this does (see [`RunStore::live_runner`]).
static LOCAL_RUNNERS: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

/// The run directories runners of this process are executing.
pub fn local_runner_dirs() -> Vec<PathBuf> {
    local_runners().iter().cloned().collect()
}

fn local_runners() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<PathBuf>> {
    LOCAL_RUNNERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a run's launcher does before the run's record turns terminal:
/// [`RunStore::add_before_terminal`] registers one, and the runner of this
/// process runs every registered hook once, in registration order, right
/// before its final write of a terminal status (`run_workflow`), or at the
/// end of the run's reject cleanup (`run_reject_cleanup`, whose record is
/// already `Rejected`). A pause runs none: the run has not ended. A workflow
/// root's launcher finishes the root's own netflow this way, so a
/// coordinator that pulls the stream on a terminal `run.json` gets the whole
/// of it (spec 2026-10-14 remote netflow transport §N2).
pub type BeforeTerminal =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

/// The before-terminal hooks of runs this process is executing, keyed like
/// [`LOCAL_RUNNERS`] by run directory. Taken by the runner that ends the run.
static BEFORE_TERMINAL: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Vec<BeforeTerminal>>>,
> = std::sync::LazyLock::new(Default::default);

fn before_terminal_hooks(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<PathBuf, Vec<BeforeTerminal>>> {
    BEFORE_TERMINAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl RunStore {
    /// Register `hook` to run before `run_id`'s record turns terminal (see
    /// [`BeforeTerminal`]). A launcher that outlives the runner's pass takes
    /// what it registered back with [`RunStore::take_before_terminal`] once
    /// the run is paused or failed to start, and does the work itself.
    pub fn add_before_terminal(&self, run_id: &str, hook: BeforeTerminal) {
        before_terminal_hooks()
            .entry(self.root.join(run_id))
            .or_default()
            .push(hook);
    }

    /// Every hook registered for `run_id` that has not run, in registration
    /// order; none is registered afterwards.
    pub fn take_before_terminal(&self, run_id: &str) -> Vec<BeforeTerminal> {
        before_terminal_hooks()
            .remove(&self.root.join(run_id))
            .unwrap_or_default()
    }
}

/// A runner of this process executing a run — held for the runner's whole
/// lifetime ([`RunStore::claim_runner`], [`RunStore::register_runner`]).
/// Dropping it unregisters the runner.
#[derive(Debug)]
pub struct RunnerGuard {
    key: PathBuf,
}

impl Drop for RunnerGuard {
    fn drop(&mut self) {
        local_runners().remove(&self.key);
    }
}

/// Outcome of [`RunStore::claim_runner`].
#[derive(Debug)]
pub enum RunnerClaim {
    /// The caller is now the run's one runner. `record` is the on-disk
    /// record after the claim.
    Claimed {
        record: Box<RunRecord>,
        guard: RunnerGuard,
    },
    /// Another live runner (process `pid`) is executing the run; it applies
    /// every recorded gate decision itself.
    Live { pid: u32 },
    /// The run is `Cancelled` on disk.
    Cancelled,
    /// The run already finished: `status` (`Completed`, `Failed` or
    /// `Rejected`) is on disk.
    Finished { status: RunStatus },
}

/// Outcome of [`RunStore::finish_runner`].
#[derive(Debug)]
pub enum RunnerFinish {
    /// The runner's final state was written; the record as written.
    Written(Box<RunRecord>),
    /// The run is `Cancelled` on disk; nothing was written.
    Cancelled,
    /// Gates the runner was about to park were decided meanwhile; nothing
    /// was written. The runner applies these and carries on.
    NewDecisions(Vec<GateDecision>),
}

impl RunStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn run_dir(&self, run_id: &str) -> PathBuf {
        self.root.join(run_id)
    }

    fn run_json(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("run.json")
    }

    fn step_results_log(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("step_results.jsonl")
    }

    fn unit_checkpoints_log(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("unit_checkpoints.jsonl")
    }

    fn attempts_log(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("attempts.jsonl")
    }

    /// Sub-run directory: lives under the parent's run dir so cleanup
    /// follows parent lifecycle. See spec § 5.1.
    /// The `sub/` directory a given id's own sub-runs live under —
    /// `<root>/<id>/sub/`. Shared by [`Self::sub_run_dir`] (which appends
    /// one more sub-run id) and [`Self::sub_run_ids`] (which lists it), so
    /// a future layout change to this one path component can't drift the
    /// write side and the read side apart the way two independent
    /// `.join("sub")` call sites could.
    fn sub_dir(&self, parent_run_id: &str) -> PathBuf {
        self.run_dir(parent_run_id).join("sub")
    }

    fn sub_run_dir(&self, parent_run_id: &str, sub_run_id: &str) -> PathBuf {
        self.sub_dir(parent_run_id).join(sub_run_id)
    }

    fn sub_run_transcript(&self, parent_run_id: &str, sub_run_id: &str) -> PathBuf {
        self.sub_run_dir(parent_run_id, sub_run_id)
            .join("transcript.jsonl")
    }

    fn workflow_snapshot(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("workflow.yaml")
    }

    fn run_envelope(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("run_envelope.json")
    }

    fn artifact_manifest(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("artifact_manifest.json")
    }

    /// Create the run directory and persist initial `run.json` and
    /// the workflow YAML snapshot. Returns the created `RunRecord`.
    ///
    /// Returns [`RunStoreError::AlreadyExists`] if `run.json` is
    /// present at the resolved path — used by the cron-tick polled-
    /// events tier to skip re-delivery of the same logical event
    /// without re-firing the workflow. Manual runs use `run_<ULID>`
    /// ids which never collide so this branch is invisible to them.
    pub fn create(
        &self,
        record: RunRecord,
        workflow_yaml: &str,
    ) -> Result<RunRecord, RunStoreError> {
        let dir = self.run_dir(&record.id);
        if self.run_json(&record.id).is_file() {
            return Err(RunStoreError::AlreadyExists(record.id));
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::write(self.workflow_snapshot(&record.id), workflow_yaml)?;
        // Touch the step-results + unit-checkpoint + attempts logs so
        // subsequent appends don't need to create+open.
        File::create(self.step_results_log(&record.id))?;
        File::create(self.unit_checkpoints_log(&record.id))?;
        File::create(self.attempts_log(&record.id))?;
        write_atomic(
            &self.run_json(&record.id),
            &serde_json::to_vec_pretty(&record)?,
        )?;
        Ok(record)
    }

    pub fn write_run_envelope(
        &self,
        run_id: &str,
        envelope: &RunEnvelope,
    ) -> Result<(), RunStoreError> {
        if self.run_json(run_id).is_file() {
            return Err(RunStoreError::AlreadyExists(run_id.to_string()));
        }
        let dir = self.run_dir(run_id);
        std::fs::create_dir_all(&dir)?;
        write_atomic(
            &self.run_envelope(run_id),
            &serde_json::to_vec_pretty(envelope)?,
        )?;
        Ok(())
    }

    /// Allocate a sub-run directory under an existing parent run and
    /// return `(sub_run_id, transcript_path)`. The `sub_run_id` is
    /// `sub_<ULID>`. Caller is the [`crate::runner`] when it spawns
    /// a child agent run via the `dispatch_agent` tool — it uses the
    /// returned id for the child agent's `run_id` and the path for
    /// `transcript_path`. See
    /// `docs/superpowers/specs/2026-05-08-rupu-sub-agent-dispatch-design.md`
    /// § 5.1 for the directory layout.
    pub fn create_sub_run(
        &self,
        parent_run_id: &str,
        agent: &str,
    ) -> Result<(String, PathBuf), RunStoreError> {
        let _ = agent; // currently unused at the storage layer; carried
                       // for future telemetry / sub-run listing.
        let sub_run_id = format!("sub_{}", ulid::Ulid::new());
        let dir = self.sub_run_dir(parent_run_id, &sub_run_id);
        std::fs::create_dir_all(&dir)?;
        let transcript = self.sub_run_transcript(parent_run_id, &sub_run_id);
        // Touch the transcript file so the printer's tailer can attach
        // immediately (it tolerates empty/missing files but a present
        // empty file removes a class of "did the runner start yet?"
        // races during testing).
        File::create(&transcript)?;
        Ok((sub_run_id, transcript))
    }

    /// Record that the run `run_id` is a process child of another run
    /// (`<runs>/<run_id>/launch.json`), so a resume keeps its depth,
    /// ceiling, caps and usage root (W7 D18).
    pub fn write_launch_link(
        &self,
        run_id: &str,
        link: &rupu_runtime::argv::LaunchLink,
    ) -> Result<(), RunStoreError> {
        let dir = self.run_dir(run_id);
        std::fs::create_dir_all(&dir)?;
        let bytes = serde_json::to_vec_pretty(link).map_err(std::io::Error::other)?;
        std::fs::write(dir.join("launch.json"), bytes)?;
        Ok(())
    }

    /// The link [`Self::write_launch_link`] recorded for `run_id`; `None` for
    /// a run nobody launched.
    pub fn read_launch_link(&self, run_id: &str) -> Option<rupu_runtime::argv::LaunchLink> {
        let bytes = std::fs::read(self.run_dir(run_id).join("launch.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// The transcript of the sub-run `sub_run_id`, under whichever run
    /// dispatched it (`<runs>/<parent>/sub/<sub_run_id>/transcript.jsonl`):
    /// what `rupu run --continue <sub_…>` continues (W7, L13). `None` for an
    /// id that is not a plain `sub_` id or that no run holds.
    pub fn find_sub_run(&self, sub_run_id: &str) -> Option<PathBuf> {
        let plain = sub_run_id.starts_with("sub_")
            && sub_run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !plain {
            return None;
        }
        std::fs::read_dir(&self.root)
            .ok()?
            .filter_map(Result::ok)
            .map(|parent| {
                self.sub_run_transcript(&parent.file_name().to_string_lossy(), sub_run_id)
            })
            .find(|t| t.is_file())
    }

    /// Immediate sub-run ids of `run_id` — one directory-listing level of
    /// `<runs>/<run_id>/sub/`, the exact directory [`Self::create_sub_run`]
    /// writes into (see [`Self::sub_run_dir`]). This is the public
    /// enumeration `rupu-cp`'s netflow read path (and any other future
    /// consumer) needs to discover a run's dispatched sub-agents — there
    /// was previously no way to list them at all, only to compute a path
    /// for an id you already had.
    ///
    /// Degrades to an empty vec for a run with no sub-runs, a `sub/`
    /// directory that doesn't exist yet, or one that can't be read
    /// (permissions, races) — matches every other read in this store:
    /// missing data is not an error here, only genuinely malformed input
    /// would be, and there is no such input for a directory listing.
    /// Order is whatever `read_dir` yields, not guaranteed stable.
    ///
    /// A degrade past "the directory simply doesn't exist" (the ordinary
    /// case for a run with no sub-runs) is logged at debug — mirrors
    /// `netflow_sink::for_run`'s precedent for a best-effort capture
    /// degrade. This subsystem exists to eliminate "traffic with no
    /// record and no error"; a permissions failure that silently hides a
    /// sub-agent's ledger (and its unrecoverable `Dropped` count) from
    /// every caller of [`Self::sub_run_ids_recursive`] would be exactly
    /// that, with nothing anywhere to notice it happened.
    pub fn sub_run_ids(&self, run_id: &str) -> Vec<String> {
        let dir = self.sub_dir(run_id);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::debug!(
                        run_id,
                        path = ?dir,
                        error = %e,
                        "sub-run directory unreadable; any sub-agent ledger under it \
                         (and its Dropped count) is invisible to this read"
                    );
                }
                return Vec::new();
            }
        };
        entries
            .filter_map(|entry| {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        tracing::debug!(
                            run_id,
                            error = %e,
                            "unreadable entry in a sub-run directory listing; skipped"
                        );
                        return None;
                    }
                };
                // `file_type()` reuses the `dirent` info `read_dir` already
                // fetched on platforms that provide it, rather than
                // `entry.path().is_dir()`'s extra `stat` per entry. A type
                // that can't be determined (rare — a race, or a filesystem
                // that doesn't report it) is logged and skipped rather than
                // silently treated as "not a directory": the entry's ledger
                // may be perfectly readable even though its type wasn't.
                match entry.file_type() {
                    Ok(ft) if ft.is_dir() => entry.file_name().into_string().ok(),
                    Ok(_) => None,
                    Err(e) => {
                        tracing::debug!(
                            run_id,
                            path = ?entry.path(),
                            error = %e,
                            "could not determine file type for a sub-run directory \
                             entry; skipped even though its ledger may be readable"
                        );
                        None
                    }
                }
            })
            .collect()
    }

    /// Every sub-run id reachable from `run_id`, at any depth: a
    /// dispatched sub-agent can itself dispatch sub-agents (up to
    /// `rupu-tools::MAX_LAUNCH_DEPTH`, currently 5 — this crate
    /// has no dependency on `rupu-tools` and must not gain one just to
    /// reference that constant, so [`MAX_SUB_RUN_RECURSION_DEPTH`] below
    /// is deliberately its own, more generous, backstop rather than a
    /// mirror of it).
    ///
    /// Reaching the whole tree means re-querying [`Self::sub_run_ids`]
    /// once per discovered id, NOT walking the literal filesystem tree
    /// from `run_id`'s own directory: `sub_run_dir`'s doc comment notes
    /// each level's `sub/` directory is keyed off that level's bare id,
    /// under the store's root, not nested inside the physical parent
    /// path — so a grandchild's directory is `<root>/<child_id>/sub/`,
    /// not `<root>/<run_id>/sub/<child_id>/sub/`. This walk mirrors that
    /// scheme exactly.
    ///
    /// This data comes from disk — possibly hand-edited or reached
    /// through a symlink — so two defenses apply, per the task's "don't
    /// trust the data" requirement:
    /// - **Cycles**: a `visited` set records every id already expanded;
    ///   an id seen again (however it's reached) is never re-expanded,
    ///   so a directory graph with a cycle still terminates and each id
    ///   is queried exactly once.
    /// - **Pathological depth**: even with no repeated id, descent stops
    ///   at [`MAX_SUB_RUN_RECURSION_DEPTH`] rather than recursing without
    ///   bound. Hitting the cap silently truncates that branch — a
    ///   partial result is safer than a hung or failing request, and no
    ///   real dispatch tree should ever come close to the cap.
    ///
    /// Sound against cross-parent misattribution: `sub_run_id`s are
    /// `sub_<ULID>`, effectively globally unique, so `<root>/<id>/sub/`
    /// can only ever have been populated by a dispatch that used `id` as
    /// its own `parent_run_id` — i.e. a true descendant of `run_id`.
    /// Starting the walk anywhere else could never reach it.
    pub fn sub_run_ids_recursive(&self, run_id: &str) -> Vec<String> {
        self.sub_run_edges_recursive(run_id)
            .into_iter()
            .map(|(_parent, child)| child)
            .collect()
    }

    /// The `(parent, child)` edges of the same walk
    /// [`Self::sub_run_ids_recursive`] performs (which is this, with the
    /// parent dropped): one edge per newly discovered sub-run, where
    /// `parent` is the id whose `sub/` directory the child was listed
    /// under. Carrying the parent lets a caller rebuild each child's
    /// on-disk path (`<root>/<parent>/sub/<child>/…`) without a second
    /// tree scan. Same cycle (`visited`) and depth
    /// ([`MAX_SUB_RUN_RECURSION_DEPTH`]) guards, so it terminates on any
    /// on-disk shape.
    fn sub_run_edges_recursive(&self, run_id: &str) -> Vec<(String, String)> {
        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        visited.insert(run_id.to_string());
        let mut out = Vec::new();
        let mut frontier = vec![(run_id.to_string(), 0u32)];
        while let Some((id, depth)) = frontier.pop() {
            if depth >= MAX_SUB_RUN_RECURSION_DEPTH {
                continue;
            }
            for child in self.sub_run_ids(&id) {
                if visited.insert(child.clone()) {
                    out.push((id.clone(), child.clone()));
                    frontier.push((child, depth + 1));
                }
            }
        }
        out
    }

    /// Find the agent instance named `codename` (`crew/role#n>…`) inside a
    /// run. Returns `(agent_run_id, transcript_path)`.
    ///
    /// Search order:
    /// 1. step records, then fan-out item records (`step_results.jsonl`) —
    ///    the static-slot instances;
    /// 2. the run's `events.jsonl`: `AgentStarted` (`agent_run_id`) and
    ///    `DispatchStarted` (`sub_run_id`) carry the minted codename and the
    ///    transcript path, which covers dispatched sub-agents at any depth
    ///    in a workflow run;
    /// 3. a walk of the sub-run tree for runs with no event log (standalone
    ///    `rupu run`, or a torn `events.jsonl`): sub-runs live under the
    ///    DISPATCHING agent's run id — `<root>/<parent>/sub/<sub_id>/` where
    ///    `<parent>` is the run itself, a step/unit agent run id, or another
    ///    sub-run id (grandchildren: `<root>/sub_X/sub/sub_Y/`) — so the walk
    ///    starts from the run id plus every step/item run id and recurses,
    ///    matching each transcript's first-line `RunStart.codename`.
    pub fn find_instance(
        &self,
        run_id: &str,
        codename: &str,
    ) -> Result<Option<(String, PathBuf)>, RunStoreError> {
        let steps = self.read_step_results(run_id)?;
        for rec in &steps {
            if rec.codename.as_deref() == Some(codename) {
                return Ok(Some((rec.run_id.clone(), rec.transcript_path.clone())));
            }
        }
        for rec in &steps {
            for item in &rec.items {
                if item.codename.as_deref() == Some(codename) {
                    return Ok(Some((item.run_id.clone(), item.transcript_path.clone())));
                }
            }
        }
        if let Some(hit) = self.find_instance_in_events(run_id, codename) {
            return Ok(Some(hit));
        }
        let mut roots = vec![run_id.to_string()];
        for rec in &steps {
            roots.push(rec.run_id.clone());
            roots.extend(rec.items.iter().map(|i| i.run_id.clone()));
        }
        roots.retain(|id| !id.is_empty());
        Ok(self.find_instance_in_sub_tree(&roots, codename))
    }

    /// `events.jsonl` scan for [`Self::find_instance`]. Unparseable lines
    /// (a torn tail, a future event variant) are skipped.
    fn find_instance_in_events(&self, run_id: &str, codename: &str) -> Option<(String, PathBuf)> {
        let file = File::open(self.events_path(run_id)).ok()?;
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let Ok(ev) = serde_json::from_str::<crate::executor::Event>(&line) else {
                continue;
            };
            match ev {
                crate::executor::Event::AgentStarted {
                    codename: Some(c),
                    agent_run_id,
                    transcript_path,
                    ..
                } if c == codename => return Some((agent_run_id, transcript_path)),
                crate::executor::Event::DispatchStarted {
                    codename: Some(c),
                    sub_run_id,
                    transcript_path,
                    ..
                } if c == codename => return Some((sub_run_id, transcript_path)),
                _ => {}
            }
        }
        None
    }

    /// Sub-run tree walk for [`Self::find_instance`], rooted at every id in
    /// `roots`. Cycle- and depth-guarded like [`Self::sub_run_ids_recursive`].
    fn find_instance_in_sub_tree(
        &self,
        roots: &[String],
        codename: &str,
    ) -> Option<(String, PathBuf)> {
        let mut visited: std::collections::HashSet<String> = roots.iter().cloned().collect();
        let mut frontier: Vec<(String, u32)> = roots.iter().map(|r| (r.clone(), 0)).collect();
        while let Some((parent, depth)) = frontier.pop() {
            if depth >= MAX_SUB_RUN_RECURSION_DEPTH {
                continue;
            }
            for child in self.sub_run_ids(&parent) {
                if !visited.insert(child.clone()) {
                    continue;
                }
                let path = self.sub_run_transcript(&parent, &child);
                if transcript_codename(&path).as_deref() == Some(codename) {
                    return Some((child, path));
                }
                frontier.push((child, depth + 1));
            }
        }
        None
    }

    /// Transcript path of a dispatched sub-run:
    /// `<root>/<parent>/sub/<sub>/transcript.jsonl`. `parent_run_id` is the
    /// id of the *dispatching agent's* run (for a workflow step, the step
    /// agent's `run_<ULID>`, not the workflow run id).
    pub fn sub_run_transcript_path(&self, parent_run_id: &str, sub_run_id: &str) -> PathBuf {
        self.sub_run_transcript(parent_run_id, sub_run_id)
    }

    /// Every transcript a workflow run has written to (or is writing to):
    /// `step_results.jsonl` (finished steps + their fan-out items), the
    /// live `events.jsonl` (in-flight units, retry attempts, linear
    /// steps, `dispatch_agent` children), and the dispatched sub-run
    /// tree — deduped by [`rupu_transcript::transcript_key`], first
    /// occurrence wins. `step_results` is read first, so a durable step
    /// label beats an event-derived one for the same transcript.
    ///
    /// `host` is the placement any sighting stated (first one wins), else
    /// the host a `step_started` placed the transcript's step on
    /// ([`placed_step_from_event_line`]).
    ///
    /// Sub-runs live under the *dispatching agent's* run id, which for a
    /// workflow step is the step agent's run id rather than `run_id`, so
    /// the sub-run walk starts from `run_id` AND from every key found by
    /// the first two sources. Best-effort throughout: a missing or
    /// garbled file contributes nothing rather than failing the read.
    pub fn known_transcripts(&self, run_id: &str) -> Vec<KnownTranscript> {
        let mut out: Vec<KnownTranscript> = Vec::new();
        let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut push = |k: KnownTranscript, out: &mut Vec<KnownTranscript>| match index.get(&k.key)
        {
            None => {
                index.insert(k.key.clone(), out.len());
                out.push(k);
            }
            Some(&i) => {
                if out[i].host.is_none() {
                    out[i].host = k.host;
                }
            }
        };
        let mut placed_steps: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if let Ok(body) = std::fs::read_to_string(self.step_results_log(run_id)) {
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                for k in known_transcripts_from_step_result_line(line) {
                    push(k, &mut out);
                }
            }
        }
        if let Ok(body) = std::fs::read_to_string(self.events_path(run_id)) {
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                if let Some(k) = known_transcript_from_event_line(line) {
                    push(k, &mut out);
                } else if let Some((step, host)) = placed_step_from_event_line(line) {
                    placed_steps.entry(step).or_insert(host);
                }
            }
        }
        let mut roots: Vec<String> = vec![run_id.to_string()];
        roots.extend(out.iter().map(|k| k.key.clone()));
        for k in self.dispatched_transcripts(roots.iter().map(String::as_str)) {
            push(k, &mut out);
        }
        for k in &mut out {
            if k.host.is_none() {
                k.host = k
                    .step_id
                    .as_ref()
                    .and_then(|s| placed_steps.get(s))
                    .cloned();
            }
        }
        out
    }

    /// The sub-run-walk half of [`Self::known_transcripts`]: every
    /// dispatched sub-run transcript reachable from any of `roots` (a
    /// workflow run id, or the transcript key of an agent run that may have
    /// dispatched children), at any depth, deduped by sub-run id,
    /// `step_id: None`. Exposed so an incremental consumer (the CP usage
    /// index) that already tails `step_results.jsonl` / `events.jsonl`
    /// itself can run just the walk without re-reading both files. Same
    /// cycle and depth guards as [`Self::sub_run_ids_recursive`].
    pub fn dispatched_transcripts<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> Vec<KnownTranscript> {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out = Vec::new();
        for root in roots {
            for (parent, sub) in self.sub_run_edges_recursive(root) {
                if seen.insert(sub.clone()) {
                    let path = self.sub_run_transcript(&parent, &sub);
                    out.push(KnownTranscript {
                        key: sub,
                        step_id: None,
                        path,
                        host: None,
                    });
                }
            }
        }
        out
    }

    /// Path to the run's `step_results.jsonl` (for incremental tailers).
    pub fn step_results_path(&self, run_id: &str) -> PathBuf {
        self.step_results_log(run_id)
    }

    /// Load a run by id.
    pub fn load(&self, run_id: &str) -> Result<RunRecord, RunStoreError> {
        match read_record(&self.run_json(run_id)) {
            Ok(Some(rec)) => Ok(RunRecord::clone(&rec)),
            Ok(None) => Err(RunStoreError::NotFound(run_id.to_string())),
            Err(FileCacheError::Io(e)) => Err(e.into()),
            Err(FileCacheError::Parse(e)) => Err(e.into()),
        }
    }

    /// Update the top-level `run.json`. Used when status flips
    /// (Pending → Running → Completed/Failed/etc.) or when
    /// approval-related fields are populated.
    pub fn update(&self, record: &RunRecord) -> Result<(), RunStoreError> {
        let path = self.run_json(&record.id);
        if !path.parent().map(|p| p.exists()).unwrap_or(false) {
            return Err(RunStoreError::NotFound(record.id.clone()));
        }
        write_atomic(&path, &serde_json::to_vec_pretty(record)?)?;
        Ok(())
    }

    /// Serialize a read-modify-write of `run.json` against another
    /// process's (a `cancel` from the CLI or `cp serve` racing the runner's
    /// own terminal flip) with an exclusive flock on `run.json.lock` next
    /// to it. Both critical sections are a few local file operations, so
    /// the wait is bounded by [`RUN_JSON_LOCK_WAIT`]: a holder stuck longer
    /// than that is wedged, and the caller then proceeds unlocked (the
    /// pre-lock behavior) rather than hanging — logged. The lock is held
    /// while the returned file is alive.
    ///
    /// The wait blocks the calling thread (a polled non-blocking flock with
    /// a short sleep), so the methods that take it (`cancel`, `pause`,
    /// `reap_if_orphaned`, `expire_if_overdue`, `expire_gate_if_overdue`,
    /// `approve_gate`, `reject_gate`, `request_resume_approval`,
    /// `claim_resume`, `release_resume_claim`, `clear_resume`,
    /// `clear_reject_cleanup`, `update_unless_cancelled`,
    /// `modify_unless_cancelled`, `modify_if_status`, `modify_fields`) are
    /// called from an async
    /// context through [`RunStore::blocking`], never directly on a runtime
    /// worker. Not re-entrant: a holder calls the `_locked` variants, never
    /// a method that takes it again.
    fn lock_run_json(&self, run_id: &str) -> Option<File> {
        if !self.run_dir(run_id).is_dir() {
            return None;
        }
        let path = self.run_dir(run_id).join("run.json.lock");
        let file = match OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "could not open the run lock");
                return None;
            }
        };
        let deadline = std::time::Instant::now() + RUN_JSON_LOCK_WAIT;
        loop {
            match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Some(file),
                Err(e) if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN => {
                    if std::time::Instant::now() >= deadline {
                        tracing::warn!(
                            path = %path.display(),
                            "the run lock was held for more than {RUN_JSON_LOCK_WAIT:?}; proceeding without it"
                        );
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "could not lock the run lock");
                    return None;
                }
            }
        }
    }

    /// Safety-critical cancellation and resume must never continue unlocked.
    /// Uses the same inode/flock as legacy writers, with no-follow checks and
    /// the same bounded wait. A missing or replaced lock is a refusal.
    /// A run that doesn't exist is [`RunStoreError::NotFound`], as `load`
    /// reports it: the lock is taken before the record is read.
    fn require_run_json_lock(&self, run_id: &str) -> Result<File, RunStoreError> {
        self.open_run_json_lock(run_id).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => RunStoreError::NotFound(run_id.to_string()),
            _ => RunStoreError::Io(e),
        })
    }

    #[cfg(unix)]
    fn open_run_json_lock(&self, run_id: &str) -> std::io::Result<File> {
        use rustix::fs::{open, openat, statat, AtFlags, Mode, OFlags};
        use std::os::unix::fs::MetadataExt;
        if run_id.is_empty()
            || run_id.len() > 256
            || !run_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid run identity",
            ));
        }
        let directory = self.root.canonicalize()?.join(run_id);
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let mut root = open("/", flags, Mode::empty())?;
        for component in directory.components() {
            match component {
                std::path::Component::RootDir => (),
                std::path::Component::Normal(name) => {
                    root = openat(&root, name, flags, Mode::empty())?
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "invalid run directory",
                    ))
                }
            }
        }
        let file = File::from(rupu_runtime::retention_lease::open_or_create_at(
            &root,
            "run.json.lock",
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid run lock",
            ));
        }
        let deadline = std::time::Instant::now() + RUN_JSON_LOCK_WAIT;
        loop {
            match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(error)
                    if error == rustix::io::Errno::WOULDBLOCK
                        || error == rustix::io::Errno::AGAIN =>
                {
                    if std::time::Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "run mutation is busy; reload before retrying",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => return Err(std::io::Error::from(error)),
            }
        }
        let named = statat(&root, "run.json.lock", AtFlags::SYMLINK_NOFOLLOW)?;
        if named.st_dev as u64 != meta.dev() || named.st_ino as u64 != meta.ino() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "run lock changed during acquisition",
            ));
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    fn open_run_json_lock(&self, run_id: &str) -> std::io::Result<File> {
        self.lock_run_json(run_id).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "run mutation lock unavailable",
            )
        })
    }

    /// Write `record` unless the run was cancelled on disk in the meantime
    /// — the runner's terminal flip (and its pause write), which must never
    /// overwrite a `Cancelled` another process landed while the run was
    /// finishing. Under the run lock the current record is re-read first.
    /// Returns `Ok(true)` when `record` was written, `Ok(false)` when the
    /// on-disk `Cancelled` was preserved and nothing was written.
    pub fn update_unless_cancelled(&self, record: &RunRecord) -> Result<bool, RunStoreError> {
        let _lock = self.lock_run_json(&record.id);
        if let Ok(current) = self.load(&record.id) {
            if current.status == RunStatus::Cancelled {
                return Ok(false);
            }
        }
        self.update(record)?;
        Ok(true)
    }

    /// Load → `modify` → write `run.json`, under the run lock, unless the run
    /// is `Cancelled` on disk: the writers that touch the record mid-run (the
    /// active step, loop progress, a resumed run's pid) must never turn a
    /// cancel that landed since their last look back into `Running`.
    /// `modify` returns whether the record is to be written. Returns the
    /// record after `modify` (written when it asked), or `None` when the
    /// on-disk `Cancelled` was preserved — `modify` did not run and nothing
    /// was written.
    pub fn modify_unless_cancelled(
        &self,
        run_id: &str,
        modify: impl FnOnce(&mut RunRecord) -> bool,
    ) -> Result<Option<RunRecord>, RunStoreError> {
        let _lock = self.lock_run_json(run_id);
        let mut record = self.load(run_id)?;
        if record.status == RunStatus::Cancelled {
            return Ok(None);
        }
        if modify(&mut record) {
            self.update(&record)?;
        }
        Ok(Some(record))
    }

    /// Compare-and-swap on `run.json`: load → `modify` → write under the
    /// run lock, only while the run's on-disk status is still `expected` —
    /// the status the caller decided on. The CLI resume's flip to
    /// `Running` uses it: a cancel (or another resume) that landed since
    /// the caller looked must not be overwritten and must not let the run
    /// start, while a run the caller loaded as `Cancelled` and resumes on
    /// purpose still flips. Returns `Ok(Ok(record))` with what was written,
    /// or `Ok(Err(current))` with the on-disk record when its status is no
    /// longer `expected` — nothing written, `modify` not run. The wait
    /// blocks its thread: async callers go through [`RunStore::blocking`].
    pub fn modify_if_status(
        &self,
        run_id: &str,
        expected: RunStatus,
        modify: impl FnOnce(&mut RunRecord),
    ) -> Result<Result<RunRecord, RunRecord>, RunStoreError> {
        let _lock = self.require_run_json_lock(run_id)?;
        #[cfg(unix)]
        if matches!(
            expected,
            RunStatus::Failed | RunStatus::Rejected | RunStatus::Cancelled
        ) {
            // An explicit retry is the only path that clears an execution
            // cancellation barrier. Re-read the CAS input under the strict
            // observation mutation lock, and exclude an old invocation or
            // rejection cleanup before publishing Running. A crash between
            // update and clear remains fail-closed.
            let retry = crate::execution_observation::RetryGuard::acquire(&self.run_dir(run_id))?;
            let mut record = retry.load()?;
            if record.status != expected {
                return Ok(Err(record));
            }
            let original = record.clone();
            modify(&mut record);
            let restarting = record.status == RunStatus::Running;
            let _idle = if restarting {
                Some(retry.idle_owner(&original)?)
            } else {
                None
            };
            self.update(&record)?;
            if restarting {
                retry.clear_cancelled()?;
            }
            return Ok(Ok(record));
        }
        let mut record = self.load(run_id)?;
        if record.status != expected {
            return Ok(Err(record));
        }
        modify(&mut record);
        self.update(&record)?;
        Ok(Ok(record))
    }

    /// Load → `modify` → write `run.json` under the run lock, whatever the
    /// run's status: for the fields no status transition owns and every
    /// status carries — the portable-run metadata written after a workflow
    /// run (backend, worker, wake, manifest path), which a run cancelled or
    /// failed meanwhile needs as much as a completed one (`source_wake_id`
    /// is what labels its trigger). `modify` touches only such fields,
    /// never the status, the terminal fields or the gate set, so a cancel
    /// (or any other write) that landed since the caller's last look is
    /// kept exactly as it is; it returns whether the record is to be
    /// written. Returns the record after `modify`. The wait blocks its
    /// thread: async callers go through [`RunStore::blocking`].
    pub fn modify_fields(
        &self,
        run_id: &str,
        modify: impl FnOnce(&mut RunRecord) -> bool,
    ) -> Result<RunRecord, RunStoreError> {
        let _lock = self.lock_run_json(run_id);
        let mut record = self.load(run_id)?;
        if modify(&mut record) {
            self.update(&record)?;
        }
        Ok(record)
    }

    /// Run `f` with a handle to this store on the blocking pool — for the
    /// async callers of the methods that take the run lock, whose bounded
    /// wait would otherwise stall a runtime worker thread. A task that did
    /// not complete (it panicked, or the runtime cancelled it at shutdown)
    /// comes back as the closure's own error type, through
    /// [`RunStoreError::TaskFailed`] — never as a panic on the caller's
    /// thread.
    pub async fn blocking<U, E, F>(&self, f: F) -> Result<U, E>
    where
        U: Send + 'static,
        E: From<RunStoreError> + Send + 'static,
        F: FnOnce(RunStore) -> Result<U, E> + Send + 'static,
    {
        let store = RunStore::new(self.root.clone());
        match tokio::task::spawn_blocking(move || f(store)).await {
            Ok(result) => result,
            Err(join) => Err(E::from(RunStoreError::TaskFailed(join.to_string()))),
        }
    }

    /// The pid of the live runner executing `record`, if one is: its
    /// recorded `runner_pid` is a running process — for this process's own
    /// pid, only while a runner of this process holds the run (a pid a
    /// caller wrote just before handing the run to its runner is not one).
    pub fn live_runner(&self, record: &RunRecord) -> Option<u32> {
        let pid = record.runner_pid?;
        let live = if pid == std::process::id() {
            local_runners().contains(&self.run_dir(&record.id))
        } else {
            pid_is_running(pid)
        };
        live.then_some(pid)
    }

    /// Register this process as executing `run_id` (a fresh run, whose
    /// record it just created with its own pid). Held until the runner
    /// finishes.
    pub fn register_runner(&self, run_id: &str) -> RunnerGuard {
        let key = self.run_dir(run_id);
        local_runners().insert(key.clone());
        RunnerGuard { key }
    }

    /// Become the one runner of an existing run (a resume), under the run
    /// lock: unless the run finished on disk (`Cancelled`, or any other
    /// [terminal](RunStatus::is_terminal) status) or another live runner
    /// already executes it ([`live_runner`](Self::live_runner)), record this
    /// process as its runner. A gate decision recorded while a runner
    /// executes the run therefore never starts a second runner — the
    /// caller gets [`RunnerClaim::Live`] and the live runner applies the
    /// decision itself. And a runner that arrives after the run finished —
    /// a `workflow resume` spawned just before the run's own runner
    /// finished it — never re-enters it: its steps would run again (LLM
    /// cost, tool side effects) and its final write would overwrite the
    /// finished status. A resume that retries a finished run takes it back
    /// to `Running` itself before it claims. The wait blocks its thread:
    /// async callers go through [`RunStore::blocking`].
    pub fn claim_runner(&self, run_id: &str) -> Result<RunnerClaim, RunStoreError> {
        let _lock = self.require_run_json_lock(run_id)?;
        match rupu_runtime::managed_execution::read_owner(&self.root.join(run_id)) {
            Ok(Some(owner)) if owner.kind == "remote_unit" => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "remote mirror cannot be claimed as a local execution",
                )
                .into());
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let mut record = self.load(run_id)?;
        if record.status == RunStatus::Cancelled {
            return Ok(RunnerClaim::Cancelled);
        }
        if record.status.is_terminal() {
            return Ok(RunnerClaim::Finished {
                status: record.status,
            });
        }
        if let Some(pid) = self.live_runner(&record) {
            return Ok(RunnerClaim::Live { pid });
        }
        record.runner_pid = Some(std::process::id());
        self.update(&record)?;
        let guard = self.register_runner(run_id);
        Ok(RunnerClaim::Claimed {
            record: Box::new(record),
            guard,
        })
    }

    /// The runner's final write, under the run lock and against the
    /// CURRENT on-disk record — never the runner's own snapshot, which
    /// would undo a decision, marker or cancel another process recorded
    /// while it ran:
    /// - `Cancelled` on disk → nothing is written.
    /// - a gate in `parked` (the gates the runner is about to leave
    ///   parked) has a recorded decision → nothing is written; the runner
    ///   applies it and carries on. Checked under the same lock as the
    ///   write, so a decision landing between the runner's last look and
    ///   its park is never lost: it is either seen here, or recorded after
    ///   this write cleared `runner_pid`, when its decider can claim the
    ///   run itself.
    /// - otherwise `apply` updates the record, which is written.
    ///
    /// `applied` — the decisions the runner applied, as `(step_id,
    /// decided_at)` — are dropped from `gate_decisions` first (a gate in a
    /// loop parks again after its last iteration's decision was applied;
    /// that one is not new).
    ///
    /// The wait blocks its thread: async callers go through
    /// [`RunStore::blocking`].
    pub fn finish_runner(
        &self,
        run_id: &str,
        parked: &[String],
        applied: &[(String, DateTime<Utc>)],
        apply: impl FnOnce(&mut RunRecord),
    ) -> Result<RunnerFinish, RunStoreError> {
        let _lock = self.lock_run_json(run_id);
        let mut record = self.load(run_id)?;
        if record.status == RunStatus::Cancelled {
            return Ok(RunnerFinish::Cancelled);
        }
        record.gate_decisions.retain(|d| {
            !applied
                .iter()
                .any(|(id, at)| *id == d.step_id && *at == d.decided_at)
        });
        let decided: Vec<GateDecision> = record
            .gate_decisions
            .iter()
            .filter(|d| parked.contains(&d.step_id))
            .cloned()
            .collect();
        if !decided.is_empty() {
            return Ok(RunnerFinish::NewDecisions(decided));
        }
        apply(&mut record);
        self.update(&record)?;
        Ok(RunnerFinish::Written(Box::new(record)))
    }

    /// Whether this run's gate decisions are path-scoped decisions a runner
    /// applies — a non-linear workflow, which the DAG scheduler runs and
    /// which can park several gates at once — rather than the legacy
    /// single-cursor run's, whose reject finalizes the run directly.
    /// Best-effort: an unreadable snapshot keeps the legacy behavior.
    fn path_scoped_gates(&self, run_id: &str) -> bool {
        self.read_workflow_snapshot(run_id)
            .ok()
            .and_then(|body| crate::workflow::Workflow::parse(&body).ok())
            .is_some_and(|wf| crate::workflow::is_nonlinear(&wf))
    }

    /// Append one completed step's record to `step_results.jsonl`.
    /// We use append-mode + a single `write_all` so the entry is
    /// either fully present or absent — no partial JSON lines.
    pub fn append_step_result(
        &self,
        run_id: &str,
        record: &StepResultRecord,
    ) -> Result<(), RunStoreError> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.step_results_log(run_id))?;
        f.write_all(&line)?;
        Ok(())
    }

    /// Read every step-result row for a run, in append order.
    pub fn read_step_results(&self, run_id: &str) -> Result<Vec<StepResultRecord>, RunStoreError> {
        let path = self.step_results_log(run_id);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let f = File::open(path)?;
        let reader = BufReader::new(f);
        let mut out = Vec::new();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            // Skip malformed rows rather than failing the read —
            // matches how the transcript reader treats partial
            // writes. The CLI 'show-run' view would rather render N-1
            // valid rows than fail entirely.
            if let Ok(rec) = serde_json::from_str::<StepResultRecord>(&line) {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Append one fan-out unit's checkpoint to `unit_checkpoints.jsonl`.
    /// Append-mode + a single `write_all`, so a crash mid-write leaves
    /// the line either fully present or absent. Called by the runner as
    /// each `for_each` unit finishes (success or failure) so resume can
    /// replay the finished units. Concurrent units (and concurrent fan-out
    /// steps of one DAG run) finish at the same instant, so appends are
    /// serialized: a multi-KB line is not guaranteed to land in one write.
    pub fn append_unit_checkpoint(
        &self,
        run_id: &str,
        checkpoint: &UnitCheckpoint,
    ) -> Result<(), RunStoreError> {
        static APPEND: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let mut line = serde_json::to_vec(checkpoint)?;
        line.push(b'\n');
        let _serialized = APPEND.lock().unwrap_or_else(|p| p.into_inner());
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.unit_checkpoints_log(run_id))?;
        f.write_all(&line)?;
        Ok(())
    }

    /// Read every unit checkpoint for a run, in append order. A missing
    /// file yields an empty vec (a run that never reached a fan-out
    /// step, or a pre-resume-feature run). Malformed lines are skipped,
    /// mirroring `read_step_results`.
    pub fn read_unit_checkpoints(
        &self,
        run_id: &str,
    ) -> Result<Vec<UnitCheckpoint>, RunStoreError> {
        let path = self.unit_checkpoints_log(run_id);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let f = File::open(path)?;
        let reader = BufReader::new(f);
        let mut out = Vec::new();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<UnitCheckpoint>(&line) {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Append one agent-attempt row to `attempts.jsonl`. Called as an
    /// agent run *starts*, so an interrupted run still leaves a record of
    /// the transcript to continue from. Append-mode + a single
    /// `write_all` (a crash mid-write leaves the line fully present or
    /// absent), serialized behind this fn's own mutex because concurrent
    /// units / parallel sub-steps start attempts at the same instant and a
    /// multi-KB line is not guaranteed to land in one write. The mutex is
    /// deliberately separate from `append_unit_checkpoint`'s: the two logs
    /// are independent files and shouldn't contend.
    pub fn append_attempt(&self, run_id: &str, a: &AttemptRecord) -> Result<(), RunStoreError> {
        static APPEND: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let mut line = serde_json::to_vec(a)?;
        line.push(b'\n');
        let _serialized = APPEND.lock().unwrap_or_else(|p| p.into_inner());
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.attempts_log(run_id))?;
        f.write_all(&line)?;
        Ok(())
    }

    /// Read every attempt row for a run, in append order. A missing file
    /// yields an empty vec (a run that never started an agent attempt, or
    /// one that predates the ledger). Malformed lines are skipped,
    /// mirroring `read_unit_checkpoints`.
    pub fn read_attempts(&self, run_id: &str) -> Result<Vec<AttemptRecord>, RunStoreError> {
        let path = self.attempts_log(run_id);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let f = File::open(path)?;
        let reader = BufReader::new(f);
        let mut out = Vec::new();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<AttemptRecord>(&line) {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Return the workflow YAML body persisted at run start.
    pub fn read_workflow_snapshot(&self, run_id: &str) -> Result<String, RunStoreError> {
        let path = self.workflow_snapshot(run_id);
        if !path.is_file() {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        }
        Ok(std::fs::read_to_string(path)?)
    }

    pub fn read_run_envelope(&self, run_id: &str) -> Result<RunEnvelope, RunStoreError> {
        let path = self.run_envelope(run_id);
        if !path.is_file() {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        }
        let body = std::fs::read(&path)?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// [`Self::read_run_envelope`] through a process-wide [`FileCache`]: a
    /// listing that asks every run for its envelope costs a `stat` per run
    /// once the files have been read. `Ok(None)` when the run has none.
    pub fn read_run_envelope_cached(
        &self,
        run_id: &str,
    ) -> Result<Option<std::sync::Arc<RunEnvelope>>, RunStoreError> {
        match envelope_cache().read(&self.run_envelope(run_id), |body| {
            serde_json::from_slice::<RunEnvelope>(body)
        }) {
            Ok(v) => Ok(v),
            Err(FileCacheError::Io(e)) => Err(e.into()),
            Err(FileCacheError::Parse(e)) => Err(e.into()),
        }
    }

    /// Cheap existence check across both scopes: true if `run_id` names a
    /// `run.json` under the active run dir OR the archived one. Two
    /// `is_file` stats, no directory scan and no JSON parse — the fast
    /// path a fragment resolver uses to skip `list()`/`list_archived()`
    /// (which deserialize every run.json) when the caller already passed
    /// an exact id.
    pub fn exists(&self, run_id: &str) -> bool {
        self.run_json(run_id).is_file()
            || self.archive_root().join(run_id).join("run.json").is_file()
    }

    pub fn run_json_path(&self, run_id: &str) -> PathBuf {
        self.run_json(run_id)
    }

    pub fn workflow_snapshot_path(&self, run_id: &str) -> PathBuf {
        self.workflow_snapshot(run_id)
    }

    pub fn run_envelope_path(&self, run_id: &str) -> PathBuf {
        self.run_envelope(run_id)
    }

    pub fn write_artifact_manifest(
        &self,
        run_id: &str,
        manifest: &ArtifactManifest,
    ) -> Result<PathBuf, RunStoreError> {
        let dir = self.run_dir(run_id);
        if !dir.exists() {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        }
        let path = self.artifact_manifest(run_id);
        write_atomic(&path, &serde_json::to_vec_pretty(manifest)?)?;
        Ok(path)
    }

    pub fn read_artifact_manifest(&self, run_id: &str) -> Result<ArtifactManifest, RunStoreError> {
        let path = self.artifact_manifest(run_id);
        if !path.is_file() {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        }
        let body = std::fs::read(&path)?;
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn artifact_manifest_path(&self, run_id: &str) -> PathBuf {
        self.artifact_manifest(run_id)
    }

    /// `<run>/customer_dir` — the directory the launch looked the run's
    /// customer up from, as one line. `workflow resume` reads it so a
    /// resumed run keeps its customer when its `workspace_path` (an autoflow
    /// issue worktree, a temp clone) lies under no assignment. Runs that
    /// predate it have none; resume then uses `workspace_path`.
    pub fn customer_dir_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("customer_dir")
    }

    /// Persist [`Self::customer_dir_path`], atomically. A path that is not
    /// UTF-8 is refused (workspace records refuse those too).
    pub fn write_customer_dir(&self, run_id: &str, dir: &Path) -> Result<(), RunStoreError> {
        if !self.run_dir(run_id).is_dir() {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        }
        let text = dir.to_str().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("customer lookup dir is not UTF-8: {}", dir.display()),
            )
        })?;
        write_atomic(
            &self.customer_dir_path(run_id),
            format!("{text}\n").as_bytes(),
        )?;
        Ok(())
    }

    /// The run's persisted customer lookup dir; `None` when the run has
    /// none (it predates the file) or the file is blank.
    pub fn read_customer_dir(&self, run_id: &str) -> Result<Option<PathBuf>, RunStoreError> {
        match std::fs::read_to_string(self.customer_dir_path(run_id)) {
            Ok(text) => {
                let line = text.trim_end_matches(['\n', '\r']);
                Ok((!line.is_empty()).then(|| PathBuf::from(line)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Path to the executor's event stream log for a run.
    pub fn events_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("events.jsonl")
    }

    /// Path to the run's usage ledger (one JSON row per LLM call; see
    /// `usage_ledger`).
    pub fn usage_ledger_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("usage.jsonl")
    }

    /// Read run records from an arbitrary runs root (active or archive),
    /// newest first. Shared by `list` / `list_archived`. Each `run.json` is
    /// statted, and only re-read when it changed (see [`read_record`]).
    fn list_in(root: &std::path::Path) -> Result<Vec<RunRecord>, RunStoreError> {
        let mut out: Vec<RunRecord> = Vec::new();
        let rd = match std::fs::read_dir(root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        let mut seen = std::collections::HashSet::new();
        for entry in rd.flatten() {
            let p = entry.path().join("run.json");
            if let Ok(Some(rec)) = read_record(&p) {
                out.push(RunRecord::clone(&rec));
                seen.insert(p);
            }
        }
        // Forget records this root no longer holds (deleted / archived runs).
        record_cache().retain(|p| !p.starts_with(root) || seen.contains(p));
        out.sort_by_key(|r| std::cmp::Reverse(r.started_at));
        Ok(out)
    }

    /// List every run currently on disk, newest-first by
    /// `started_at`. Malformed `run.json` files are skipped.
    pub fn list(&self) -> Result<Vec<RunRecord>, RunStoreError> {
        Self::list_in(&self.root)
    }

    /// Directory holding archived runs — sibling of the active runs dir
    /// (`<global>/runs` → `<global>/runs-archive`). `RunStore::new` over it
    /// reads an archived run's own files (its ledger and logs move with it).
    pub fn archive_root(&self) -> PathBuf {
        self.root.with_file_name("runs-archive")
    }

    /// List archived runs (reads `<root>/../runs-archive`), newest first.
    pub fn list_archived(&self) -> Result<Vec<RunRecord>, RunStoreError> {
        Self::list_in(&self.archive_root())
    }

    /// Move `runs/<id>` → `runs-archive/<id>` (reversible). Requires the run
    /// to exist and be in a terminal state. The run dir carries its own
    /// transcript artifacts, so the rename takes them with it.
    pub fn archive(&self, run_id: &str) -> Result<(), RunStoreError> {
        let src = self.run_dir(run_id);
        if !src.join("run.json").is_file() {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        }
        let rec: RunRecord = serde_json::from_slice(&std::fs::read(src.join("run.json"))?)?;
        if !rec.status.is_terminal() {
            return Err(RunStoreError::NotTerminal(run_id.to_string()));
        }
        let dst = self.archive_root().join(run_id);
        if dst.exists() {
            return Err(RunStoreError::AlreadyExists(run_id.to_string()));
        }
        std::fs::create_dir_all(self.archive_root())?;
        std::fs::rename(&src, &dst)?;
        Ok(())
    }

    /// Move `runs-archive/<id>` → `runs/<id>`.
    pub fn restore(&self, run_id: &str) -> Result<(), RunStoreError> {
        let src = self.archive_root().join(run_id);
        if !src.join("run.json").is_file() {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        }
        let dst = self.run_dir(run_id);
        if dst.exists() {
            return Err(RunStoreError::AlreadyExists(run_id.to_string()));
        }
        std::fs::create_dir_all(&self.root)?;
        std::fs::rename(&src, &dst)?;
        Ok(())
    }

    /// Permanently remove the run directory from whichever scope holds it.
    /// No terminal-state guard here — the CP/CLI layer enforces that.
    pub fn delete(&self, run_id: &str) -> Result<(), RunStoreError> {
        let active = self.run_dir(run_id);
        let archived = self.archive_root().join(run_id);
        let target = if active.is_dir() {
            active
        } else if archived.is_dir() {
            archived
        } else {
            return Err(RunStoreError::NotFound(run_id.to_string()));
        };
        std::fs::remove_dir_all(&target)?;
        Ok(())
    }

    /// If `record` is in `AwaitingApproval` and its `expires_at`
    /// (when set) is in the past relative to `now`, resolve the
    /// timed-out gate's `on_timeout` routing (`None` ⇒ `Fail`, today's
    /// unconditional behavior):
    ///
    /// - `Fail` — transition the record to `Failed` with an "expired"
    ///   error message, persist, append a `RunFailed` terminal event.
    ///   Fully handled here, as today.
    /// - `Reject` — transition the record to `Rejected` (mirroring
    ///   [`reject`](Self::reject)'s field mutations), persist, append a
    ///   `RunCompleted { status: Rejected }` terminal event. The
    ///   CALLER is responsible for then running the gate's
    ///   `on_reject` cleanup chain (same path `reject` uses) — this
    ///   method only finalizes the run's terminal state.
    /// - `Approve` — mutate NOTHING; the record stays `AwaitingApproval`
    ///   exactly as it was. The CALLER resumes it exactly like an
    ///   operator approve.
    ///
    /// Returns `Ok(Some(action))` when expiry fired (telling the
    /// caller which action was taken/is needed), `Ok(None)` when the
    /// record wasn't overdue. Used by the CLI's `approve` / `reject` /
    /// `runs` paths (and Plan 4's cp-serve sweep) to enforce the
    /// timeout lazily — no daemon needed.
    ///
    /// **Sole-gate only (Phase 2, Task 5b-1 boundary):** this whole-run
    /// expiry check operates on `record.expires_at` (the derived-compat
    /// mirror of the awaiting-set's FIRST gate — see `RunRecord::awaiting`'s
    /// doc). It intentionally no-ops (`Ok(None)`) for a record whose
    /// awaiting-set has more than one gate: expiring ONE gate out of a
    /// still-parked set must NOT fail/reject the whole run out from under
    /// the other gates, and a real per-gate timeout sweep (which gate,
    /// which policy, does the run stay open) is Task 5b-2's job alongside
    /// the rest of the CP/CLI gate-sweep ripple. For the legacy/single-gate
    /// case (every record producible today, and every DAG run until Task
    /// 5b-2 lands) this is unchanged — the set always has exactly one
    /// element there, so this guard never fires.
    ///
    /// On a path-scoped run ([`path_scoped_gates`](Self::path_scoped_gates))
    /// `Reject` records the gate's rejection in `gate_decisions` for a
    /// runner to apply instead of finalizing the run — see
    /// [`reject_gate`](Self::reject_gate).
    ///
    /// `record` is what the caller loaded earlier; the decision is made
    /// again from what the disk holds, under the run lock, so a cancel
    /// (a reject), an approve or a resume that landed since is preserved —
    /// never overwritten with the expiry. `record` is brought up to date
    /// with the disk whenever the lock was taken (the early returns on
    /// the caller's copy touch nothing). The wait blocks its thread: async
    /// callers go through [`RunStore::blocking`].
    pub fn expire_if_overdue(
        &self,
        record: &mut RunRecord,
        now: DateTime<Utc>,
        on_timeout: Option<TimeoutAction>,
    ) -> Result<Option<TimeoutAction>, RunStoreError> {
        if record.status != RunStatus::AwaitingApproval
            || record.awaiting_gates().len() > 1
            || record.expires_at.is_none_or(|expires_at| now <= expires_at)
        {
            return Ok(None);
        }
        let _lock = self.lock_run_json(&record.id);
        let mut current = self.load(&record.id)?;
        let outcome = self.expire_if_overdue_locked(&mut current, now, on_timeout, None);
        *record = current;
        outcome
    }

    /// [`expire_if_overdue`](Self::expire_if_overdue)'s decision and write
    /// on a record loaded under the run lock the caller holds (the gate
    /// methods, which load → decide → write under one lock).
    /// `path_scoped`: whether the run's gate decisions are path-scoped,
    /// decided by the caller (`None`: read it from the snapshot, only when a
    /// `Reject` actually fires).
    fn expire_if_overdue_locked(
        &self,
        record: &mut RunRecord,
        now: DateTime<Utc>,
        on_timeout: Option<TimeoutAction>,
        path_scoped: Option<bool>,
    ) -> Result<Option<TimeoutAction>, RunStoreError> {
        if record.status != RunStatus::AwaitingApproval {
            return Ok(None);
        }
        if record.awaiting_gates().len() > 1 {
            return Ok(None);
        }
        let Some(expires_at) = record.expires_at else {
            return Ok(None);
        };
        if now <= expires_at {
            return Ok(None);
        }
        let action = on_timeout.unwrap_or(TimeoutAction::Fail);
        if action == TimeoutAction::Approve {
            // Gate policy resolves the timed-out wait to an
            // auto-approve: leave the record untouched (still
            // `AwaitingApproval`) and tell the caller to proceed
            // exactly as if an operator had approved it.
            return Ok(Some(TimeoutAction::Approve));
        }
        let waited = expires_at - record.awaiting_since.unwrap_or(record.started_at);
        let message = format!(
            "approval expired: paused at step `{}` waited longer than {}s without approval",
            record.awaiting_step_id.as_deref().unwrap_or("?"),
            waited.num_seconds()
        );
        if action == TimeoutAction::Reject
            && path_scoped.unwrap_or_else(|| self.path_scoped_gates(&record.id))
        {
            // Path-scoped (spec §7): the timeout rejects only this gate's
            // path. Recorded for a runner to apply — the rest of the run
            // (a join on another path, an independent branch) still runs.
            let Some(step_id) = record.awaiting_step_id.clone() else {
                return Ok(None);
            };
            record.record_gate_decision(GateDecision {
                step_id,
                verdict: GateVerdict::Rejected,
                via: "timeout".to_string(),
                approver: None,
                reason: Some(message),
                decided_at: now,
            });
            self.update(record)?;
            return Ok(Some(TimeoutAction::Reject));
        }
        record.finished_at = Some(now);
        record.error_message = Some(message);
        match action {
            TimeoutAction::Fail => {
                record.status = RunStatus::Failed;
                // Task 5b-1 follow-up: clear the timed-out gate from
                // `awaiting` and re-sync the compat fields so a terminal
                // (Failed) record has NO parked gate in EITHER
                // representation. Leaving `awaiting` populated here while
                // clearing only `expires_at` (this arm's pre-5b-1 shape)
                // left `awaiting=[gate]` disagreeing with
                // `awaiting_step_id: None` on a Failed run — invisible
                // while every reader still used the compat fields, but a
                // phantom parked gate the moment a reader (Task 5b-2)
                // switches to `awaiting`. The step id this arm used to
                // keep the compat fields around for (post-mortem
                // inspection) is preserved anyway: `error_message`,
                // built above, embeds it.
                record.awaiting.clear();
                record.sync_awaiting_compat();
                self.update(record)?;
                self.append_terminal_event(
                    &record.id,
                    &crate::executor::Event::RunFailed {
                        run_id: record.id.clone(),
                        error: record
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "approval expired".into()),
                        finished_at: now,
                    },
                );
                Ok(Some(TimeoutAction::Fail))
            }
            TimeoutAction::Reject => {
                record.status = RunStatus::Rejected;
                // Task 5b-1 follow-up: clear via the set + sync (not the
                // four manual field-assignments this arm used before) so
                // `awaiting` and the compat fields agree on this
                // terminal record — see the Fail arm's comment above for
                // the full rationale (same fix, same reasoning).
                record.awaiting.clear();
                record.sync_awaiting_compat();
                self.update(record)?;
                self.append_terminal_event(
                    &record.id,
                    &crate::executor::Event::RunCompleted {
                        run_id: record.id.clone(),
                        status: RunStatus::Rejected,
                        finished_at: now,
                    },
                );
                Ok(Some(TimeoutAction::Reject))
            }
            TimeoutAction::Approve => unreachable!("handled above"),
        }
    }

    /// Public entry to [`gate_on_timeout`](Self::gate_on_timeout) for
    /// out-of-crate callers (the cp-serve gate sweep, Plan 4) that need to
    /// resolve a paused run's gate `on_timeout` routing before calling
    /// [`expire_if_overdue`](Self::expire_if_overdue) themselves. Same
    /// best-effort `None`-on-any-failure contract as the private resolver.
    ///
    /// **Sole-gate-shaped** — resolves the policy for `record.awaiting_step_id`
    /// (the compat mirror of the awaiting-set's FIRST gate). Task 5b-2a's
    /// per-gate callers (the gate sweep, once a run genuinely batch-parks
    /// more than one gate) want
    /// [`resolve_gate_timeout_for`](Self::resolve_gate_timeout_for) instead,
    /// which takes the target gate's own step id explicitly.
    pub fn resolve_gate_timeout(&self, record: &RunRecord) -> Option<TimeoutAction> {
        self.gate_on_timeout(record)
    }

    /// Per-gate counterpart to [`resolve_gate_timeout`](Self::resolve_gate_timeout)
    /// (Task 5b-2a, spec §7/§8): resolve the `on_timeout` routing configured
    /// on the gate NODE named `step_id`, independent of which gate (if any)
    /// the compat fields mirror. Every concurrently-parked gate can carry a
    /// different `on_timeout` policy, so the gate sweep must resolve each
    /// one by its own id rather than assuming "the sole/first gate" like
    /// [`resolve_gate_timeout`](Self::resolve_gate_timeout) does. Same
    /// best-effort `None`-on-any-failure contract.
    pub fn resolve_gate_timeout_for(
        &self,
        record: &RunRecord,
        step_id: &str,
    ) -> Option<TimeoutAction> {
        self.gate_on_timeout_for_step(record, step_id)
    }

    /// Resolve the `on_timeout` routing configured on the gate NODE
    /// `record` is paused at, by loading the run's persisted workflow
    /// snapshot. `None` — collapsing to
    /// [`expire_if_overdue`](Self::expire_if_overdue)'s default `Fail`
    /// — covers two shapes: the legitimate case (no awaiting step, or
    /// the step isn't a gate NODE / has no `on_timeout` set) and the
    /// should-never-happen case (the persisted snapshot is unreadable
    /// or fails to parse, even though it parsed fine when the run
    /// started) — the latter is logged loudly since it signals
    /// corrupted on-disk state, not an absent policy.
    fn gate_on_timeout(&self, record: &RunRecord) -> Option<TimeoutAction> {
        let step_id = record.awaiting_step_id.as_deref()?;
        self.gate_on_timeout_for_step(record, step_id)
    }

    /// Shared body of [`gate_on_timeout`](Self::gate_on_timeout) and
    /// [`resolve_gate_timeout_for`](Self::resolve_gate_timeout_for) — same
    /// snapshot-load-and-resolve logic, parametrized by an explicit
    /// `step_id` instead of always reading it off `record.awaiting_step_id`.
    fn gate_on_timeout_for_step(&self, record: &RunRecord, step_id: &str) -> Option<TimeoutAction> {
        let body = match self.read_workflow_snapshot(&record.id) {
            Ok(body) => body,
            Err(e) => {
                tracing::warn!(
                    run_id = %record.id,
                    error = %e,
                    "could not read workflow snapshot to resolve gate on_timeout; \
                     defaulting to `fail`"
                );
                return None;
            }
        };
        let workflow = match crate::workflow::Workflow::parse(&body) {
            Ok(wf) => wf,
            Err(e) => {
                tracing::warn!(
                    run_id = %record.id,
                    error = %e,
                    "could not parse persisted workflow snapshot to resolve gate on_timeout; \
                     defaulting to `fail`"
                );
                return None;
            }
        };
        crate::workflow::gate_timeout_action(&workflow, step_id)
    }

    /// Per-gate counterpart to [`expire_if_overdue`](Self::expire_if_overdue)
    /// (Task 5b-2a, spec §7/§8's sweep half). `expire_if_overdue` stays
    /// sole-gate-only and byte-for-byte unchanged (the primary safety
    /// invariant); this method is what a caller that has already resolved
    /// a run's FULL awaiting set (`awaiting_gates()`) uses to time out ONE
    /// named gate while every OTHER parked gate on `record.awaiting` is
    /// left untouched.
    ///
    /// Action semantics, deliberately chosen so the sole-gate case is
    /// byte-identical to `expire_if_overdue`'s (this is what makes single-
    /// gate parity hold: with exactly one gate parked, calling this method
    /// with that gate's id reaches the SAME terminal state
    /// `expire_if_overdue` would):
    /// - `Fail` (default) — an abort-the-run policy: timing out THIS gate
    ///   fails the WHOLE run immediately, regardless of any sibling gates
    ///   still parked (a gate authored `on_timeout: fail` is an operator
    ///   directive that this gate's timeout is fatal to the run, not just
    ///   to its own path — unlike `reject`, which is inherently path-scoped).
    ///   `record.awaiting` is cleared in FULL (mirroring
    ///   `expire_if_overdue`'s Fail arm), not just the timed-out gate's
    ///   entry — a terminal `Failed` record carries no parked gate in
    ///   either representation.
    /// - `Reject` — a path-scoped decision: only THIS gate is removed from
    ///   the set. The run transitions to `Rejected` only once removing it
    ///   EMPTIES the set (mirroring [`reject_gate`](Self::reject_gate)'s
    ///   empties-the-set-transitions-out rule); otherwise the record stays
    ///   `AwaitingApproval` with the remaining gates untouched. The CALLER
    ///   is responsible for then running this gate's own `on_reject`
    ///   cleanup chain — same contract as `expire_if_overdue`'s Reject arm.
    /// - `Approve` — mutate NOTHING; the record stays `AwaitingApproval`
    ///   exactly as it was. The CALLER resumes THIS gate exactly like an
    ///   operator approve (`approve_gate(.., Some(step_id))`).
    ///
    /// Returns `Ok(Some(action))` when this gate's expiry fired (telling
    /// the caller which action was taken/is needed), `Ok(None)` when it
    /// wasn't overdue — covering: the run isn't `AwaitingApproval`,
    /// `step_id` isn't currently one of the parked gates, or that gate has
    /// no `timeout_seconds` set.
    ///
    /// On a path-scoped run ([`path_scoped_gates`](Self::path_scoped_gates))
    /// `Reject` never finalizes the run: the gate's rejection is recorded in
    /// `gate_decisions` for a runner to apply (prune its path, run its
    /// `on_reject` chain) while every other path carries on — the caller
    /// starts one, as for `Approve`.
    ///
    /// `record` is what the caller listed earlier; the decision is made
    /// again from what the disk holds, under the run lock, so a reject, an
    /// approve or a resume that landed since is preserved — never
    /// overwritten with the expiry. `record` is brought up to date with
    /// the disk whenever the lock was taken (the early returns on the
    /// caller's copy touch nothing). The wait blocks its thread: async
    /// callers go through [`RunStore::blocking`].
    pub fn expire_gate_if_overdue(
        &self,
        record: &mut RunRecord,
        step_id: &str,
        now: DateTime<Utc>,
        on_timeout: Option<TimeoutAction>,
    ) -> Result<Option<TimeoutAction>, RunStoreError> {
        let overdue = record.status == RunStatus::AwaitingApproval
            && record
                .awaiting_gates()
                .iter()
                .any(|g| g.step_id == step_id && g.expires_at.is_some_and(|at| now > at));
        if !overdue {
            return Ok(None);
        }
        let _lock = self.lock_run_json(&record.id);
        let mut current = self.load(&record.id)?;
        let outcome = self.expire_gate_if_overdue_locked(&mut current, step_id, now, on_timeout);
        *record = current;
        outcome
    }

    /// [`expire_gate_if_overdue`](Self::expire_gate_if_overdue)'s decision
    /// and write on a record loaded under the run lock the caller holds.
    fn expire_gate_if_overdue_locked(
        &self,
        record: &mut RunRecord,
        step_id: &str,
        now: DateTime<Utc>,
        on_timeout: Option<TimeoutAction>,
    ) -> Result<Option<TimeoutAction>, RunStoreError> {
        if record.status != RunStatus::AwaitingApproval {
            return Ok(None);
        }
        let gates = record.awaiting_gates();
        let Some(gate) = gates.iter().find(|g| g.step_id == step_id).cloned() else {
            return Ok(None);
        };
        let Some(expires_at) = gate.expires_at else {
            return Ok(None);
        };
        if now <= expires_at {
            return Ok(None);
        }
        let action = on_timeout.unwrap_or(TimeoutAction::Fail);
        if action == TimeoutAction::Approve {
            // Gate policy resolves the timed-out wait to an auto-approve:
            // leave the record untouched (still `AwaitingApproval`) and
            // tell the caller to proceed exactly as if an operator had
            // approved THIS gate.
            return Ok(Some(TimeoutAction::Approve));
        }
        let waited = expires_at - gate.since;
        let message = format!(
            "approval expired: paused at step `{step_id}` waited longer than {}s without approval",
            waited.num_seconds()
        );
        match action {
            TimeoutAction::Fail => {
                record.finished_at = Some(now);
                record.error_message = Some(message);
                record.status = RunStatus::Failed;
                // Fail is an abort-the-run policy — clear the WHOLE set,
                // not just the timed-out gate (see this method's doc).
                record.awaiting.clear();
                record.sync_awaiting_compat();
                self.update(record)?;
                self.append_terminal_event(
                    &record.id,
                    &crate::executor::Event::RunFailed {
                        run_id: record.id.clone(),
                        error: record
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "approval expired".into()),
                        finished_at: now,
                    },
                );
                Ok(Some(TimeoutAction::Fail))
            }
            TimeoutAction::Reject if self.path_scoped_gates(&record.id) => {
                record.record_gate_decision(GateDecision {
                    step_id: step_id.to_string(),
                    verdict: GateVerdict::Rejected,
                    via: "timeout".to_string(),
                    approver: None,
                    reason: Some(message),
                    decided_at: now,
                });
                self.update(record)?;
                Ok(Some(TimeoutAction::Reject))
            }
            TimeoutAction::Reject => {
                let mut remaining = gates;
                remaining.retain(|g| g.step_id != step_id);
                record.awaiting = remaining;
                if record.awaiting.is_empty() {
                    record.status = RunStatus::Rejected;
                    record.error_message = Some(message);
                    record.finished_at = Some(now);
                }
                record.sync_awaiting_compat();
                self.update(record)?;
                if record.status == RunStatus::Rejected {
                    self.append_terminal_event(
                        &record.id,
                        &crate::executor::Event::RunCompleted {
                            run_id: record.id.clone(),
                            status: RunStatus::Rejected,
                            finished_at: now,
                        },
                    );
                }
                Ok(Some(TimeoutAction::Reject))
            }
            TimeoutAction::Approve => unreachable!("handled above"),
        }
    }
}

/// Why a gate's `on_timeout: reject` fired: its recorded decision's reason
/// on a path-scoped run, else the finalized run's error message.
fn expired_reason(record: &RunRecord, step_id: &str) -> String {
    record
        .pending_decision(step_id)
        .and_then(|d| d.reason.clone())
        .or_else(|| record.error_message.clone())
        .unwrap_or_else(|| "approval expired".into())
}

/// Outcome of an approve/reject library call. Returned to callers so
/// they decide how to display it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved {
        run_id: String,
        step_id: String,
        /// I-36: who approved (the operator's OS username for a CLI/`web`
        /// call, `None` only for a caller that genuinely has no identity to
        /// give). Previously computed by every approve path and then
        /// silently discarded (`let _ = approver;`) — now returned so the
        /// caller can thread it into the gate's persisted decision
        /// (`emit_gate_result`'s `approver` field) on runner re-entry.
        approver: Option<String>,
    },
    Rejected {
        run_id: String,
        step_id: String,
        reason: String,
        /// I-36: who rejected — same contract as `Approved::approver`.
        approver: Option<String>,
    },
    Expired {
        run_id: String,
        step_id: String,
        error: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error("run not found: {0}")]
    NotFound(String),
    #[error("run is `{0}`, not `awaiting_approval`")]
    NotAwaiting(String),
    #[error("approval expired: {0}")]
    Expired(String),
    /// The gate's `on_timeout: reject` policy fired: the run has
    /// already been transitioned to `Rejected` (mirroring an operator
    /// reject) by the time this error is returned. Distinct from
    /// [`Expired`](Self::Expired) so the CLI caller can invoke the
    /// same `on_reject` cleanup chain a normal reject runs — the
    /// `step_id` is threaded through because the run record's
    /// `awaiting_step_id` is already cleared by the time this fires.
    #[error("approval expired at step `{step_id}` and gate auto-rejected: {reason}")]
    ExpiredRejected { step_id: String, reason: String },
    #[error("missing awaiting_step_id in record")]
    NoAwaitingStep,
    /// (Phase 2, Task 5b-1, spec §7.) The run has more than one gate
    /// parked and the caller didn't say which one — approving/rejecting
    /// with no gate id would be an ambiguous guess. Every caller of the
    /// gate-id-less [`RunStore::approve`]/[`RunStore::reject`] hits this
    /// the moment a DAG run genuinely batch-parks >1 gate; callers that
    /// need to target a specific gate must move to
    /// [`RunStore::approve_gate`]/[`RunStore::reject_gate`] with
    /// `Some(id)` (Task 5b-2's job for the CLI/CP surface).
    #[error(
        "run `{run_id}` has {} pending gates ({}) — specify which one",
        .candidates.len(),
        .candidates.join(", ")
    )]
    AmbiguousGate {
        run_id: String,
        candidates: Vec<String>,
    },
    /// A caller passed `gate_id: Some(id)` but `id` isn't one of the
    /// run's currently-parked gates.
    #[error("gate `{step_id}` is not awaiting approval on run `{run_id}`")]
    GateNotFound { run_id: String, step_id: String },
    /// The gate was already decided (`verdict`), and that decision is
    /// recorded for a runner to apply (`RunRecord.gate_decisions`): it
    /// stands; a second decision is refused, not applied.
    #[error("gate `{step_id}` on run `{run_id}` was already {}", .verdict.as_str())]
    GateAlreadyDecided {
        run_id: String,
        step_id: String,
        verdict: GateVerdict,
    },
    #[error("store: {0}")]
    Store(#[from] RunStoreError),
}

/// Outcome of [`RunStore::cancel`]. Returned so callers (CLI / CP web)
/// can phrase the right message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The run was paused at an approval gate; cancellation was
    /// implemented as a reject (status flips to `Rejected`).
    RejectedAwaitingApproval,
    /// The run was `Pending`/`Running`; status flipped to `Cancelled`.
    /// `pid` is the recorded runner pid (if any) and `was_running`
    /// indicates whether that pid was live (and got a TERM signal).
    MarkedCancelled { pid: Option<u32>, was_running: bool },
}

/// Exact parked-execution cancellation, which never signals a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedParkedCancelOutcome {
    Cancelled,
    AlreadyCancelled,
}

/// Current business status backed by the exact execution receipt and sidecar.
/// A terminal execution receipt alone does not establish business completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManagedExecutionStatus {
    pub status: RunStatus,
    pub owner_matches: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CancelError {
    /// The run is already in a terminal state and cannot be cancelled.
    #[error("run is already terminal (`{}`)", .0.as_str())]
    AlreadyTerminal(RunStatus),
    #[error("run not found: {0}")]
    NotFound(String),
    #[error("store: {0}")]
    Store(String),
}

/// A store failure inside a locked cancel (including a
/// [`RunStore::blocking`] task that did not complete) is reported as this
/// error, a missing run as `NotFound`.
impl From<RunStoreError> for CancelError {
    fn from(e: RunStoreError) -> Self {
        match e {
            RunStoreError::NotFound(id) => CancelError::NotFound(id),
            other => CancelError::Store(other.to_string()),
        }
    }
}

impl RunStore {
    /// Library-level approve flow: load → expire-check → mutate
    /// status → persist. Caller is responsible for re-entering
    /// `run_workflow` (CLI does this via the existing path).
    ///
    /// Back-compat wrapper over [`approve_gate`](Self::approve_gate) with
    /// `gate_id: None` — the sole-gate resolution (Task 5b-1, spec §7):
    /// identical behavior to before this task for every record that has
    /// exactly one parked gate (every record producible today), and a
    /// clear [`ApprovalError::AmbiguousGate`] rather than a silent
    /// wrong-gate approve for a genuine multi-gate DAG run. Existing
    /// callers (the CLI, the cp-serve sweep) keep compiling and behaving
    /// exactly as before unchanged; Task 5b-2 migrates them to
    /// `approve_gate` so an operator can target one gate of several.
    pub fn approve(
        &self,
        run_id: &str,
        approver: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        self.approve_gate(run_id, approver, now, None)
    }

    /// Gate-targeted approve (Task 5b-1, spec §7). `gate_id: None` behaves
    /// exactly like the legacy sole-gate [`approve`](Self::approve) —
    /// see that method's doc for the compat contract. `gate_id: Some(id)`
    /// approves exactly that gate.
    ///
    /// Path-scoped (spec §7): the gate moves from `awaiting` into
    /// `gate_decisions` and only its own path is released — the run stays
    /// `AwaitingApproval` while other gates remain parked (still
    /// approvable), and is `Running` once none is. The decision is durable:
    /// the runner the caller resumes applies it, or — when a runner is
    /// already executing the run — that live runner does
    /// ([`claim_runner`](Self::claim_runner)), so approving one gate never
    /// starts a second runner. A gate whose decision is recorded but not yet
    /// applied — either way — is [`ApprovalError::GateAlreadyDecided`]: the
    /// first decision stands (`rupu workflow resume` hands it to a runner).
    /// Under the run lock.
    pub fn approve_gate(
        &self,
        run_id: &str,
        approver: &str,
        now: chrono::DateTime<chrono::Utc>,
        gate_id: Option<&str>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        // Under the run lock across load → decide → write: a cancel (reject),
        // approve or resume landing meanwhile is seen, never overwritten.
        let _lock = self.require_run_json_lock(run_id).map_err(|e| match e {
            RunStoreError::NotFound(s) => ApprovalError::NotFound(s),
            other => ApprovalError::Store(other),
        })?;
        self.approve_gate_locked(run_id, approver, now, gate_id)
    }

    /// [`approve_gate`](Self::approve_gate) under a run lock the caller
    /// already holds ([`request_resume_approval`](Self::request_resume_approval)).
    fn approve_gate_locked(
        &self,
        run_id: &str,
        approver: &str,
        now: chrono::DateTime<chrono::Utc>,
        gate_id: Option<&str>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        let mut record = self.load(run_id).map_err(|e| match e {
            RunStoreError::NotFound(s) => ApprovalError::NotFound(s),
            other => ApprovalError::Store(other),
        })?;
        // Captured before `expire_if_overdue` can clear it (the
        // `Reject` arm mirrors `reject`'s field mutations, which
        // includes clearing `awaiting_step_id`).
        let step_id_before_expiry = record.awaiting_step_id.clone();
        let on_timeout = self.gate_on_timeout(&record);
        match self.expire_if_overdue_locked(&mut record, now, on_timeout, None)? {
            Some(TimeoutAction::Fail) => {
                return Err(ApprovalError::Expired(
                    record
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "paused run timed out".into()),
                ));
            }
            Some(TimeoutAction::Reject) => {
                let step_id = step_id_before_expiry.unwrap_or_default();
                return Err(ApprovalError::ExpiredRejected {
                    reason: expired_reason(&record, &step_id),
                    step_id,
                });
            }
            // `Approve` leaves the record untouched — fall through
            // and proceed exactly like an operator approve. `None`
            // means it wasn't overdue at all.
            Some(TimeoutAction::Approve) | None => {}
        }
        if let Some(decided) = record.targeted_decision(gate_id) {
            return Err(ApprovalError::GateAlreadyDecided {
                run_id: run_id.to_string(),
                step_id: decided.step_id,
                verdict: decided.verdict,
            });
        }
        if record.status != RunStatus::AwaitingApproval {
            return Err(ApprovalError::NotAwaiting(
                record.status.as_str().to_string(),
            ));
        }
        // Normalize a legacy (or still-sole-gate) record into the
        // canonical set and resolve WHICH gate this call targets.
        let gates = record.awaiting_gates();
        let step_id = match gate_id {
            Some(id) => {
                if !gates.iter().any(|g| g.step_id == id) {
                    return Err(ApprovalError::GateNotFound {
                        run_id: run_id.to_string(),
                        step_id: id.to_string(),
                    });
                }
                id.to_string()
            }
            None => match gates.len() {
                0 => return Err(ApprovalError::NoAwaitingStep),
                1 => gates[0].step_id.clone(),
                _ => {
                    return Err(ApprovalError::AmbiguousGate {
                        run_id: run_id.to_string(),
                        candidates: gates.iter().map(|g| g.step_id.clone()).collect(),
                    });
                }
            },
        };
        // I-38: an approve landing on this gate after its own
        // `on_timeout: approve` deadline is the gate's policy deciding, not
        // a human — the runner records `via: "timeout"` for it.
        let overdue = gates
            .iter()
            .find(|g| g.step_id == step_id)
            .and_then(|g| g.expires_at)
            .is_some_and(|exp| now > exp);
        let via = if overdue
            && self.gate_on_timeout_for_step(&record, &step_id) == Some(TimeoutAction::Approve)
        {
            "timeout"
        } else {
            "human"
        };
        record.record_gate_decision(GateDecision {
            step_id: step_id.clone(),
            verdict: GateVerdict::Approved,
            via: via.to_string(),
            approver: Some(approver.to_string()),
            reason: None,
            decided_at: now,
        });
        record.error_message = None;
        self.update(&record)?;
        Ok(ApprovalDecision::Approved {
            run_id: run_id.to_string(),
            step_id,
            approver: Some(approver.to_string()),
        })
    }

    /// Back-compat wrapper over [`reject_gate`](Self::reject_gate) with
    /// `gate_id: None` — see [`approve`](Self::approve)'s doc for the
    /// identical sole-gate-resolution / ambiguity-guard contract.
    pub fn reject(
        &self,
        run_id: &str,
        approver: &str,
        reason: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        self.reject_gate(run_id, approver, reason, now, None)
    }

    /// Gate-targeted reject (Task 5b-1, spec §7). `gate_id: None` behaves
    /// exactly like the legacy sole-gate [`reject`](Self::reject).
    /// `gate_id: Some(id)` rejects exactly that gate.
    ///
    /// On a path-scoped run (a non-linear workflow — see
    /// [`path_scoped_gates`](Self::path_scoped_gates)) the rejection is
    /// path-scoped (spec §7): the gate moves from `awaiting` into
    /// `gate_decisions` exactly like an approval, and a runner applies it —
    /// prunes only what is reachable solely through the gate, runs the
    /// gate's `on_reject` chain, and carries on with every other path. The
    /// run stays `AwaitingApproval` while other gates remain parked and is
    /// `Running` once none is; it is never finalized here, so a sibling's
    /// path (or a join it shares) is not ended by this gate's rejection.
    /// The caller resumes the run (the CLI), asks the resume worker for a
    /// runner ([`request_resume_rejection`](Self::request_resume_rejection)),
    /// or leaves it to the live runner. A gate whose decision is recorded
    /// but not yet applied — either way — is
    /// [`ApprovalError::GateAlreadyDecided`]: the first decision stands.
    ///
    /// On a legacy single-cursor run (one gate at a time) the reject
    /// finalizes the run `Rejected` here, and the caller runs the gate's
    /// `on_reject` chain ([`RejectCleanupMarker`]). Under the run lock.
    pub fn reject_gate(
        &self,
        run_id: &str,
        approver: &str,
        reason: &str,
        now: chrono::DateTime<chrono::Utc>,
        gate_id: Option<&str>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        // Under the run lock across load → decide → write: a cancel (reject),
        // approve or resume landing meanwhile is seen, never overwritten.
        let _lock = self.lock_run_json(run_id);
        let path_scoped = self.path_scoped_gates(run_id);
        self.reject_gate_locked(run_id, approver, reason, now, gate_id, path_scoped)
    }

    /// [`reject_gate`](Self::reject_gate) under a run lock the caller
    /// already holds (`cancel`, which rejects an awaiting run;
    /// [`request_resume_rejection`](Self::request_resume_rejection)).
    /// `path_scoped: false` forces the legacy finalize-the-run reject
    /// (`cancel` on a run with one parked gate and no runner).
    fn reject_gate_locked(
        &self,
        run_id: &str,
        approver: &str,
        reason: &str,
        now: chrono::DateTime<chrono::Utc>,
        gate_id: Option<&str>,
        path_scoped: bool,
    ) -> Result<ApprovalDecision, ApprovalError> {
        let mut record = self.load(run_id).map_err(|e| match e {
            RunStoreError::NotFound(s) => ApprovalError::NotFound(s),
            other => ApprovalError::Store(other),
        })?;
        // Captured before `expire_if_overdue` can clear it.
        let step_id_before_expiry = record.awaiting_step_id.clone();
        let on_timeout = self.gate_on_timeout(&record);
        match self.expire_if_overdue_locked(&mut record, now, on_timeout, Some(path_scoped))? {
            Some(TimeoutAction::Fail) => {
                return Err(ApprovalError::Expired(
                    record
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "paused run timed out".into()),
                ));
            }
            Some(TimeoutAction::Reject) => {
                // The gate's own `on_timeout: reject` policy already
                // finalized this exactly as an operator reject would
                // have — report it as the same success the operator
                // asked for so the caller runs the identical
                // `on_reject` cleanup chain.
                let step_id = step_id_before_expiry.unwrap_or_default();
                return Ok(ApprovalDecision::Rejected {
                    run_id: run_id.to_string(),
                    reason: expired_reason(&record, &step_id),
                    step_id,
                    // The gate's own timeout policy made this decision, not
                    // this call's `approver` — but the operator DID observe
                    // and report it (this early return only fires from an
                    // explicit reject call), so record them as the observer
                    // rather than `None`, mirroring `resolve_approve_gate`'s
                    // `ExpiredRejected` handling on the approve side.
                    approver: Some(approver.to_string()),
                });
            }
            // `Approve` leaves the record untouched — the operator's
            // explicit reject below still wins over the gate's
            // auto-approve-on-timeout policy. `None` means it wasn't
            // overdue at all.
            Some(TimeoutAction::Approve) | None => {}
        }
        if let Some(decided) = record.targeted_decision(gate_id) {
            return Err(ApprovalError::GateAlreadyDecided {
                run_id: run_id.to_string(),
                step_id: decided.step_id,
                verdict: decided.verdict,
            });
        }
        if record.status != RunStatus::AwaitingApproval {
            return Err(ApprovalError::NotAwaiting(
                record.status.as_str().to_string(),
            ));
        }
        let mut gates = record.awaiting_gates();
        let step_id = match gate_id {
            Some(id) => {
                if !gates.iter().any(|g| g.step_id == id) {
                    return Err(ApprovalError::GateNotFound {
                        run_id: run_id.to_string(),
                        step_id: id.to_string(),
                    });
                }
                id.to_string()
            }
            None => match gates.len() {
                0 => return Err(ApprovalError::NoAwaitingStep),
                1 => gates[0].step_id.clone(),
                _ => {
                    return Err(ApprovalError::AmbiguousGate {
                        run_id: run_id.to_string(),
                        candidates: gates.iter().map(|g| g.step_id.clone()).collect(),
                    });
                }
            },
        };
        if path_scoped {
            record.record_gate_decision(GateDecision {
                step_id: step_id.clone(),
                verdict: GateVerdict::Rejected,
                via: "human".to_string(),
                approver: Some(approver.to_string()),
                reason: Some(reason.to_string()),
                decided_at: now,
            });
            self.update(&record)?;
            return Ok(ApprovalDecision::Rejected {
                run_id: run_id.to_string(),
                step_id,
                reason: reason.to_string(),
                approver: Some(approver.to_string()),
            });
        }
        gates.retain(|g| g.step_id != step_id);
        record.awaiting = gates;
        if record.awaiting.is_empty() {
            record.status = RunStatus::Rejected;
            record.error_message = Some(format!("rejected: {reason}"));
            record.finished_at = Some(now);
            // I-35: record the on_reject cleanup-pending marker so a
            // caller with no workflow runtime of its own (CP web,
            // `LocalHostConnector`/`HttpHostConnector`, the rupu-app
            // desktop executor, and `RunStore::cancel` — all of which
            // bottom out here) still gets its gate's `on_reject` chain
            // run, via the cp-serve gate sweep
            // (`list_reject_cleanup_pending`). A caller that runs the
            // chain synchronously itself (the CLI `reject` command) clears
            // this marker right after — see `RunRecord::reject_cleanup_pending`'s
            // doc for the full contract.
            //
            // I-36: `approver` (previously discarded via `let _ = approver;`)
            // rides along on the marker too — the deferred cp-serve sweep
            // consumer runs in a DIFFERENT process from this call, so it has
            // no other way to recover who rejected.
            record.reject_cleanup_pending = Some(RejectCleanupMarker {
                step_id: step_id.clone(),
                reason: reason.to_string(),
                via: "human".to_string(),
                approver: Some(approver.to_string()),
                requested_at: now,
            });
        }
        record.sync_awaiting_compat();
        self.update(&record)?;
        if record.status == RunStatus::Rejected {
            self.append_terminal_event(
                run_id,
                &crate::executor::Event::RunCompleted {
                    run_id: run_id.to_string(),
                    status: RunStatus::Rejected,
                    finished_at: now,
                },
            );
        }
        Ok(ApprovalDecision::Rejected {
            run_id: run_id.to_string(),
            step_id,
            reason: reason.to_string(),
            approver: Some(approver.to_string()),
        })
    }

    /// How long a resume claim stays valid before it can be reclaimed
    /// by another worker. A worker that picks up a run via
    /// [`claim_resume`](Self::claim_resume) is expected to finish
    /// (re-enter `run_workflow`) and call
    /// [`clear_resume`](Self::clear_resume) within this window;
    /// otherwise the run becomes eligible for re-claim so a crashed
    /// worker doesn't strand the resume.
    pub const RESUME_LEASE: chrono::Duration = chrono::Duration::minutes(5);

    /// Record an operator's retry of a finished run (`POST
    /// /api/runs/:id/retry`) before its `rupu workflow resume` is spawned:
    /// under the run lock, a run that is `Failed`, `Rejected` or `Cancelled`
    /// gets the resume marker (`resume_requested_at`, `resume_approver` =
    /// `actor`, `resume_mode` = `mode`), which the resume's flip to
    /// `Running` consumes (`mark_resumed`), so a marker still there says the
    /// retry was asked for and never took the run. The resume worker never
    /// lists a terminal run, so it leaves the marker to the retry. `Ok(Err)`
    /// carries the record as it is when it isn't one of those statuses. The
    /// wait blocks its thread: async callers go through
    /// [`RunStore::blocking`].
    pub fn request_retry(
        &self,
        run_id: &str,
        actor: &str,
        mode: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Result<RunRecord, RunRecord>, RunStoreError> {
        let _lock = self.lock_run_json(run_id);
        let record = self.load(run_id)?;
        if !matches!(
            record.status,
            RunStatus::Failed | RunStatus::Rejected | RunStatus::Cancelled
        ) {
            return Ok(Err(record));
        }
        self.mark_resume_requested(record, actor, mode, None, now)?;
        Ok(Ok(self.load(run_id)?))
    }

    /// Web/delegated resume flow (the CP's `POST /api/runs/:id/approve`,
    /// `LocalHostConnector`): the CP records decisions but has no execution
    /// runtime, so a background worker — `rupu cp serve`'s resume worker,
    /// via [`list_pending_resume`](Self::list_pending_resume) — runs the
    /// run, not the approving HTTP request.
    ///
    /// - An `AwaitingApproval` run: the approval itself is recorded now,
    ///   exactly as [`approve_gate`](Self::approve_gate) records it
    ///   (path-scoped, durable in `gate_decisions` — so two web approvals of
    ///   two gates are both kept, and a live runner picks either up), and
    ///   the `resume_requested_at` marker asks the worker for a runner
    ///   unless one is already executing the run. `gate_id` targets one
    ///   parked gate; `None` is the sole-gate case
    ///   ([`ApprovalError::AmbiguousGate`] on a multi-gate run), and a
    ///   `gate_id` naming no parked gate is
    ///   [`ApprovalError::GateNotFound`]. A gate whose `on_timeout: reject`
    ///   already fired is [`ApprovalError::ExpiredRejected`] — on a
    ///   path-scoped run that rejection is itself a recorded decision, and
    ///   the marker is set for it too.
    /// - A cooperatively `Paused` run: marker only — the worker runs
    ///   `rupu workflow resume`, which replays from `step_results.jsonl`.
    ///
    /// `mode` is the permission mode the operator chose for the resumed
    /// run (`ask` / `bypass` / `readonly`), stored on `resume_mode`;
    /// anything else (or `None`) stores `None`. `approver` is stored on the
    /// decision and on `resume_approver` (I-82).
    pub fn request_resume_approval(
        &self,
        run_id: &str,
        approver: &str,
        mode: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
        gate_id: Option<&str>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        // Under the run lock across load → decide → write: a cancel (reject),
        // approve or resume landing meanwhile is seen, never overwritten.
        let _lock = self.require_run_json_lock(run_id).map_err(|e| match e {
            RunStoreError::NotFound(s) => ApprovalError::NotFound(s),
            other => ApprovalError::Store(other),
        })?;
        let record = self.load(run_id).map_err(|e| match e {
            RunStoreError::NotFound(s) => ApprovalError::NotFound(s),
            other => ApprovalError::Store(other),
        })?;
        if record.status == RunStatus::Paused {
            // The resume path doesn't need a step id: it replays from
            // `step_results.jsonl`. Empty for a pause with no known step.
            let step_id = record.awaiting_step_id.clone().unwrap_or_default();
            self.mark_resume_requested(record, approver, mode, None, now)?;
            return Ok(ApprovalDecision::Approved {
                run_id: run_id.to_string(),
                step_id,
                approver: Some(approver.to_string()),
            });
        }
        match self.approve_gate_locked(run_id, approver, now, gate_id) {
            Ok(decision) => {
                if let ApprovalDecision::Approved { step_id, .. } = &decision {
                    self.request_runner_for(run_id, step_id, gate_id, approver, mode, now)?;
                }
                Ok(decision)
            }
            Err(ApprovalError::ExpiredRejected { step_id, reason }) => {
                self.request_runner_for(run_id, &step_id, gate_id, approver, mode, now)?;
                Err(ApprovalError::ExpiredRejected { step_id, reason })
            }
            Err(e) => Err(e),
        }
    }

    /// Web/delegated reject (the CP's `POST /api/runs/:id/reject`,
    /// `LocalHostConnector`): [`reject_gate`](Self::reject_gate), plus —
    /// when the rejection is a path-scoped decision a runner has to apply
    /// (prune the gate's path, run its `on_reject` chain, carry on with
    /// every other path) — the same `resume_requested_at` marker
    /// [`request_resume_approval`](Self::request_resume_approval) sets, so
    /// the cp-serve resume worker starts that runner unless one is already
    /// executing the run. A legacy single-cursor run's reject finalizes the
    /// run here and needs no runner: its `on_reject` chain is the gate
    /// sweep's ([`RejectCleanupMarker`]).
    pub fn request_resume_rejection(
        &self,
        run_id: &str,
        approver: &str,
        reason: &str,
        now: chrono::DateTime<chrono::Utc>,
        gate_id: Option<&str>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        let _lock = self.lock_run_json(run_id);
        let path_scoped = self.path_scoped_gates(run_id);
        let decision =
            self.reject_gate_locked(run_id, approver, reason, now, gate_id, path_scoped)?;
        if let ApprovalDecision::Rejected { step_id, .. } = &decision {
            self.request_runner_for(run_id, step_id, gate_id, approver, None, now)?;
        }
        Ok(decision)
    }

    /// Ask the resume worker for a runner for `step_id`'s recorded decision
    /// — unless there is none (a legacy reject already finalized the run),
    /// or a live runner already executes the run and will apply it.
    /// `gate_id` is the gate the caller named, recorded on the marker.
    /// Caller holds the run lock.
    fn request_runner_for(
        &self,
        run_id: &str,
        step_id: &str,
        gate_id: Option<&str>,
        approver: &str,
        mode: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RunStoreError> {
        let record = self.load(run_id)?;
        if record.pending_decision(step_id).is_none() || self.live_runner(&record).is_some() {
            return Ok(());
        }
        self.mark_resume_requested(record, approver, mode, gate_id, now)
    }

    /// Set the pending-resume marker [`list_pending_resume`](Self::list_pending_resume)
    /// scans for. `gate` (`resume_gate_id`) names the gate the caller
    /// targeted (`None` when it named none); `approver` is the requesting
    /// actor (I-82).
    fn mark_resume_requested(
        &self,
        mut record: RunRecord,
        approver: &str,
        mode: Option<&str>,
        gate: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RunStoreError> {
        record.resume_requested_at = Some(now);
        record.resume_mode = mode
            .filter(|m| matches!(*m, "ask" | "bypass" | "readonly"))
            .map(str::to_string);
        record.resume_gate_id = gate.map(str::to_string);
        record.resume_approver = Some(approver.to_string());
        self.update(&record)
    }

    /// Ask the resume worker for a runner for a run whose recorded gate
    /// decisions no runner is applying: the `workflow resume` a spawner
    /// started for them died before it claimed the run (its own rebuild
    /// failed — a config that does not parse), or a live runner crashed on
    /// a run still parked at a sibling. The decisions are durable; the
    /// marker a spawner consumes at its spawn is not, so nothing else
    /// retries them. Under the run lock, on the record as it is now: when
    /// the run is `Running` or `AwaitingApproval` with a decision recorded,
    /// has no live runner ([`live_runner`](Self::live_runner)), no marker
    /// and no live claim, and a [`RESUME_LEASE`](Self::RESUME_LEASE) — the
    /// time a spawned runner is given to claim the run — has passed since
    /// the later of its newest decision and its last re-request
    /// (`resume_rerequested_at`), the marker is set (approver `"sweep"`, no
    /// gate and no mode: the decisions carry their own), the attempt is
    /// stamped on the record, and this is `Ok(true)`; otherwise nothing is
    /// written and it is `Ok(false)`. So a run is re-requested at most once
    /// per lease: the worker consumes the marker at its spawn, and a child
    /// that dies again is not retried until the next lease. A `Paused` run
    /// is never re-requested: the operator paused it. The wait blocks its
    /// thread: async callers go through [`RunStore::blocking`].
    pub fn request_runner_for_stranded_decisions(
        &self,
        run_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RunStoreError> {
        let _lock = self.lock_run_json(run_id);
        let mut record = self.load(run_id)?;
        let last_activity = record
            .gate_decisions
            .iter()
            .map(|d| d.decided_at)
            .chain(record.resume_rerequested_at)
            .max();
        let stranded = matches!(
            record.status,
            RunStatus::Running | RunStatus::AwaitingApproval
        ) && !record.gate_decisions.is_empty()
            && record.resume_requested_at.is_none()
            && record
                .resume_claimed_at
                .is_none_or(|at| now - at > Self::RESUME_LEASE)
            && last_activity.is_some_and(|at| now - at > Self::RESUME_LEASE)
            && self.live_runner(&record).is_none();
        if !stranded {
            return Ok(false);
        }
        record.resume_rerequested_at = Some(now);
        self.mark_resume_requested(record, "sweep", None, None, now)?;
        Ok(true)
    }

    /// Runs that a web/delegated gate decision OR manual-pause resume
    /// request marked for resume and that no worker currently holds a live
    /// lease on. A run is pending when it has a `resume_requested_at`
    /// marker, is still `AwaitingApproval` or `Paused` — or `Running` with
    /// a recorded gate decision no runner has applied (its last parked gate
    /// was decided from the web) — AND either has no claim or a claim older
    /// than [`RESUME_LEASE`](Self::RESUME_LEASE).
    ///
    /// The status requirement guards against a reject/cancel-after-request
    /// race: a run that was cancelled (or otherwise finished) after the
    /// marker was set must not be resumed by its stale marker. The caller
    /// (the `cp serve` resume worker) spawns `rupu workflow resume` for a
    /// `Paused` run or one with recorded gate decisions, and `rupu
    /// workflow approve --gate` for a marker an older binary set without
    /// recording its decision. A runner already executing the run makes the
    /// spawned one hand off ([`RunStore::claim_runner`]).
    pub fn list_pending_resume(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<RunRecord>, RunStoreError> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|r| match r.status {
                RunStatus::AwaitingApproval | RunStatus::Paused => true,
                RunStatus::Running => !r.gate_decisions.is_empty(),
                _ => false,
            })
            .filter(|r| r.resume_requested_at.is_some())
            .filter(|r| match r.resume_claimed_at {
                None => true,
                Some(claimed) => now - claimed > Self::RESUME_LEASE,
            })
            .collect())
    }

    /// Try to claim a pending-resume run for `worker_id`. Returns
    /// `Ok(true)` when the claim was taken (lease was free or stale),
    /// `Ok(false)` when another worker holds a live lease.
    pub fn claim_resume(
        &self,
        run_id: &str,
        worker_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, RunStoreError> {
        // Under the run lock, from the record as it is now: a cancel that
        // landed is never overwritten — and never claimed (`Ok(false)`),
        // so the resume worker does not resume a cancelled run. The wait
        // blocks its thread: async callers go through [`RunStore::blocking`].
        let claimed = std::cell::Cell::new(false);
        self.modify_unless_cancelled(run_id, |record| {
            if let Some(at) = record.resume_claimed_at {
                if now - at <= Self::RESUME_LEASE {
                    return false;
                }
            }
            record.resume_claimed_at = Some(now);
            record.resume_claimed_by = Some(worker_id.to_string());
            claimed.set(true);
            true
        })?;
        Ok(claimed.get())
    }

    /// Release the resume claim ([`claim_resume`](Self::claim_resume))
    /// and nothing else: the gate sweep's approve hand-off, once its
    /// child is spawned, when the pending marker is not its gate's — a
    /// web approve of a sibling gate the resume worker has yet to consume
    /// — gives the lease back and leaves that marker
    /// (`resume_requested_at`, gate, approver, mode) for the worker. Under
    /// the run lock, on the record as it is now; a cancel is left alone.
    /// The wait blocks its thread: async callers go through
    /// [`RunStore::blocking`].
    pub fn release_resume_claim(&self, run_id: &str) -> Result<(), RunStoreError> {
        self.modify_unless_cancelled(run_id, |record| {
            record.resume_claimed_at = None;
            record.resume_claimed_by = None;
            true
        })?;
        Ok(())
    }

    /// Clear the pending-resume marker + claim after a worker finishes
    /// (or abandons) a resume. `now` is accepted for signature symmetry
    /// with the other resume methods even though it isn't used.
    pub fn clear_resume(
        &self,
        run_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RunStoreError> {
        let _ = now;
        // Under the run lock, touching only its own fields on the record as
        // it is now: a `Running` / `runner_pid` the spawned resume already
        // wrote stays, and a `Cancelled` is left alone entirely. The wait
        // blocks its thread: async callers go through [`RunStore::blocking`].
        self.modify_unless_cancelled(run_id, |record| {
            record.clear_resume_marker();
            record.resume_claimed_at = None;
            record.resume_claimed_by = None;
            true
        })?;
        Ok(())
    }

    /// [`clear_resume`](Self::clear_resume) for the marker a spawner looked
    /// at, and that one only: the resume worker and the gate sweep read the
    /// marker (its gate, mode, approver) without the lock, spawn the child
    /// that consumes it, and only then clear — and a web decision recorded
    /// in between overwrote the marker with one the child was not spawned
    /// for. `marked_at` is the `resume_requested_at` the spawner read
    /// (`None` when it took no marker as its own). Under the run lock, on
    /// the record as it is now: while the marker is still the one read, the
    /// marker and the claim are cleared ([`ResumeGiveBack::Cleared`]);
    /// otherwise only the claim is given back
    /// ([`release_resume_claim`](Self::release_resume_claim)) and whatever
    /// marker the run holds stays for the resume worker
    /// ([`ResumeGiveBack::ClaimReleased`]). A cancel is left alone
    /// ([`ResumeGiveBack::Cancelled`]). The wait blocks its thread: async
    /// callers go through [`RunStore::blocking`].
    pub fn clear_resume_if_marked_at(
        &self,
        run_id: &str,
        marked_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<ResumeGiveBack, RunStoreError> {
        let cleared = std::cell::Cell::new(false);
        let written = self.modify_unless_cancelled(run_id, |record| {
            record.resume_claimed_at = None;
            record.resume_claimed_by = None;
            if marked_at.is_some() && record.resume_requested_at == marked_at {
                record.clear_resume_marker();
                cleared.set(true);
            }
            true
        })?;
        Ok(match written {
            None => ResumeGiveBack::Cancelled,
            Some(_) if cleared.get() => ResumeGiveBack::Cleared,
            Some(_) => ResumeGiveBack::ClaimReleased,
        })
    }

    /// Runs the `cp serve` gate sweep must still run an `on_reject`
    /// cleanup chain for (I-35): still `Rejected` AND carrying an
    /// unconsumed [`RejectCleanupMarker`]. Mirrors
    /// [`list_pending_resume`](Self::list_pending_resume)'s marker-scan
    /// shape for the reject side.
    ///
    /// Deliberately matches on the MARKER, not on `status == Rejected`
    /// alone — a run whose chain already ran (synchronously, via the CLI
    /// `reject` command, or on a prior sweep tick) stays `Rejected`
    /// forever, but its marker is gone, so it is correctly excluded
    /// rather than re-processed every tick.
    pub fn list_reject_cleanup_pending(&self) -> Result<Vec<RunRecord>, RunStoreError> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|r| r.status == RunStatus::Rejected)
            .filter(|r| r.reject_cleanup_pending.is_some())
            .collect())
    }

    /// Clear the pending on_reject-cleanup marker after the chain has run.
    /// Called by the cp-serve sweep once `run_reject_cleanup` succeeds, and
    /// by any synchronous caller of `reject_gate` (the CLI `reject`
    /// command) that already ran the chain itself, so the sweep does not
    /// repeat the work on its next tick.
    ///
    /// Under the run lock, touching only the marker on the record as it is
    /// now; a `Cancelled` is left alone (the sweep lists `Rejected` runs
    /// only, so its marker is never re-processed). The wait blocks its
    /// thread: async callers go through [`RunStore::blocking`].
    pub fn clear_reject_cleanup(&self, run_id: &str) -> Result<(), RunStoreError> {
        self.modify_unless_cancelled(run_id, |record| {
            record.reject_cleanup_pending = None;
            true
        })?;
        Ok(())
    }

    /// Best-effort append of a terminal event to the run's
    /// `events.jsonl`. Store-side terminal transitions (cancel /
    /// reject / approval expiry) happen when no runner process is
    /// alive to emit the event — without this, live views tailing the
    /// log (SSE firehose → Situation Room) never observe the
    /// transition and show the run as running forever. Mirrors
    /// `JsonlSink`'s contract: failures are logged, never propagated
    /// (the persisted `run.json` flip above is the source of truth).
    pub(crate) fn append_terminal_event(&self, run_id: &str, ev: &crate::executor::Event) {
        use crate::executor::{EventSink, JsonlSink};
        let path = self.run_dir(run_id).join("events.jsonl");
        match JsonlSink::create(&path) {
            Ok(sink) => sink.emit(run_id, ev),
            Err(e) => tracing::warn!(
                error = %e,
                run_id,
                path = %path.display(),
                "failed to append terminal event to events.jsonl"
            ),
        }
    }

    /// Cancel a run. This is the shared backend for `rupu workflow
    /// cancel` and the CP web cancel control.
    ///
    /// - Terminal runs (`Completed`/`Failed`/`Rejected`/`Cancelled`)
    ///   yield [`CancelError::AlreadyTerminal`].
    /// - A run paused at an approval gate (`AwaitingApproval`) is
    ///   cancelled by rejecting it with `reason` — status flips to
    ///   `Rejected`; returns [`CancelOutcome::RejectedAwaitingApproval`].
    /// - A `Pending`/`Running` run is marked `Cancelled`: if its
    ///   recorded `runner_pid` is live AND is not our own process it is
    ///   sent SIGTERM, the pause and active-step fields are cleared,
    ///   `finished_at`/`error_message` are set, and
    ///   [`CancelOutcome::MarkedCancelled`] is returned.
    ///
    /// Every runner is its own process — `rupu run`, `rupu workflow run`,
    /// and the detached `rupu workflow approve` / `workflow resume` children
    /// `cp serve`'s resume worker and gate sweep spawn — so SIGTERM stops it.
    /// A `runner_pid` naming the calling process is never signalled (that
    /// would kill the caller); the run is still marked `Cancelled`.
    pub fn cancel(
        &self,
        run_id: &str,
        approver: &str,
        reason: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<CancelOutcome, CancelError> {
        // Held across load → write, against the runner's own terminal flip
        // (`update_unless_cancelled`) in its process.
        let _lock = self.lock_run_json(run_id);
        let mut record = self.load(run_id).map_err(|e| match e {
            RunStoreError::NotFound(s) => CancelError::NotFound(s),
            other => CancelError::Store(other.to_string()),
        })?;
        match record.status {
            RunStatus::Completed
            | RunStatus::Failed
            | RunStatus::Rejected
            | RunStatus::Cancelled => Err(CancelError::AlreadyTerminal(record.status)),
            // Parked at its one gate with nothing executing: cancelling the
            // run there is that gate's rejection — finalized `Rejected`
            // here, its `on_reject` chain run by the gate sweep
            // (`RejectCleanupMarker`), whatever the workflow's shape.
            RunStatus::AwaitingApproval
                if self.live_runner(&record).is_none()
                    && record.gate_decisions.is_empty()
                    && record.awaiting_gates().len() <= 1 =>
            {
                self.reject_gate_locked(run_id, approver, reason, now, None, false)
                    .map_err(|e| match e {
                        ApprovalError::NotFound(s) => CancelError::NotFound(s),
                        other => CancelError::Store(other.to_string()),
                    })?;
                Ok(CancelOutcome::RejectedAwaitingApproval)
            }
            // Everything else stops the whole run: several gates parked (no
            // one gate's rejection stands for the run), decisions recorded
            // for a runner, or a runner executing an approved path while
            // other gates stay parked — that runner is signalled like a
            // `Running` run's.
            RunStatus::Pending
            | RunStatus::Running
            | RunStatus::Paused
            | RunStatus::AwaitingApproval => {
                let pid = record.runner_pid;
                let was_running = pid.is_some_and(pid_is_running);
                // This strict barrier is independent of the legacy run.json
                // lock's fail-open behavior. Revoke scheduler observations
                // before publishing cancellation, including before the first
                // observation exists; a queued producer cannot reauthorize it.
                crate::execution_observation::revoke_for_owner(
                    &self.run_dir(run_id),
                    &record,
                    "run_cancelled",
                )
                .map_err(|e| CancelError::Store(e.to_string()))?;
                record.status = RunStatus::Cancelled;
                record.finished_at = Some(now);
                record.error_message = Some(reason.to_string());
                record.awaiting.clear();
                record.gate_decisions.clear();
                record.sync_awaiting_compat();
                record.runner_pid = None;
                record.active_step_id = None;
                record.active_step_kind = None;
                record.active_step_agent = None;
                record.active_step_transcript_path = None;
                self.update(&record)
                    .map_err(|e| CancelError::Store(e.to_string()))?;
                self.append_terminal_event(
                    run_id,
                    &crate::executor::Event::RunCompleted {
                        run_id: run_id.to_string(),
                        status: RunStatus::Cancelled,
                        finished_at: now,
                    },
                );
                // Signalled once the record says `Cancelled`: the runner's
                // signal handler reads it to end what the run launched for
                // good rather than leave it to be continued. Only a pid that
                // is live AND is NOT our own process: a `runner_pid` naming
                // the caller (say `cp serve`) must never SIGTERM it — that
                // would take down the whole control plane. Resumes run in
                // their own detached processes, so this only guards a
                // misrecorded pid; the run is still marked `Cancelled`.
                if let Some(pid) =
                    pid.filter(|pid| pid_is_running(*pid) && *pid != std::process::id())
                {
                    let _ = terminate_pid(pid);
                }
                Ok(CancelOutcome::MarkedCancelled { pid, was_running })
            }
        }
    }

    /// Read the current business outcome without resending a possibly applied
    /// cancellation. The same execution/record locks exclude concurrent resume
    /// and the sidecar must still name this exact archived execution receipt.
    pub fn managed_execution_status(
        &self,
        global: &Path,
        run_id: &str,
        expected_owner: &rupu_runtime::managed_work::OwnerStamp,
    ) -> Result<ManagedExecutionStatus, RunStoreError> {
        let _entry = rupu_runtime::managed_execution::ExecutionLease::claim(&self.root, run_id)?;
        let _lock = self.require_run_json_lock(run_id)?;
        let record = self.managed_execution_record_locked(global, run_id, expected_owner)?;
        if matches!(record.status, RunStatus::Running | RunStatus::Pending)
            || local_runners().contains(&self.run_dir(run_id))
            || record.runner_pid.is_some_and(pid_is_running)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "workflow has resumed or has a live runner; exact parked outcome is unknown",
            )
            .into());
        }
        Ok(ManagedExecutionStatus {
            status: record.status,
            owner_matches: true,
        })
    }

    // Caller holds both the execution lease and strict run.json lock.
    fn managed_execution_record_locked(
        &self,
        global: &Path,
        run_id: &str,
        expected_owner: &rupu_runtime::managed_work::OwnerStamp,
    ) -> Result<RunRecord, RunStoreError> {
        let refused = |message: &str| {
            RunStoreError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                message,
            ))
        };
        if expected_owner.kind != "workflow_run" || expected_owner.target != run_id {
            return Err(refused("parked workflow ownership target changed"));
        }
        let context = rupu_runtime::managed_work::Context::from_stamp(global, expected_owner)?;
        let execution = context.intent_record(&expected_owner.intent_id)?;
        let directory = self.run_dir(run_id).canonicalize()?;
        if execution.state != rupu_runtime::managed_work::IntentState::Terminal
            || !execution
                .storage_roots
                .iter()
                .any(|root| root.kind == "execution" && root.path == directory)
        {
            return Err(refused(
                "parked workflow execution has not been observed finished at this storage root",
            ));
        }
        if context.owner_stamp()?.as_ref() != Some(expected_owner)
            || rupu_runtime::managed_execution::read_owner(&self.run_dir(run_id))?.as_ref()
                != Some(expected_owner)
        {
            return Err(refused("parked workflow execution owner changed"));
        }
        let record = self.load(run_id)?;
        if record.id != run_id {
            return Err(refused("parked workflow record identity changed"));
        }
        Ok(record)
    }

    /// Cancel a parked managed workflow under the SAME strict run lock used by
    /// resume CAS and runner claims. This never delegates to `cancel`, because
    /// that older API may signal a runner. A stale owner, changed status, live
    /// runner or unavailable lock is a refusal, not permission to broaden scope.
    pub fn cancel_managed_parked(
        &self,
        global: &Path,
        run_id: &str,
        expected_owner: &rupu_runtime::managed_work::OwnerStamp,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ManagedParkedCancelOutcome, RunStoreError> {
        let refused = |message: &str| {
            RunStoreError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                message,
            ))
        };
        let _entry = rupu_runtime::managed_execution::ExecutionLease::claim(&self.root, run_id)?;
        let _lock = self.require_run_json_lock(run_id)?;
        let mut record = self.managed_execution_record_locked(global, run_id, expected_owner)?;
        if record.status == RunStatus::Cancelled {
            return Ok(ManagedParkedCancelOutcome::AlreadyCancelled);
        }
        if !matches!(
            record.status,
            RunStatus::Paused | RunStatus::AwaitingApproval
        ) {
            return Err(refused(
                "workflow is no longer parked; reload its current execution",
            ));
        }
        if local_runners().contains(&self.run_dir(run_id))
            || record.runner_pid.is_some_and(pid_is_running)
        {
            return Err(refused(
                "workflow has a live runner; use exact cooperative cancellation",
            ));
        }
        crate::execution_observation::revoke_for_owner(
            &self.run_dir(run_id),
            &record,
            "managed_parked_cancel",
        )?;
        record.status = RunStatus::Cancelled;
        record.finished_at = Some(now);
        record.error_message = Some("Cancelled during managed runtime drain".into());
        record.awaiting.clear();
        record.gate_decisions.clear();
        record.sync_awaiting_compat();
        record.clear_resume_marker();
        record.resume_claimed_at = None;
        record.resume_claimed_by = None;
        record.resume_rerequested_at = None;
        record.reject_cleanup_pending = None;
        record.runner_pid = None;
        record.active_step_id = None;
        record.active_step_kind = None;
        record.active_step_agent = None;
        record.active_step_transcript_path = None;
        self.clear_pause_marker(run_id)?;
        self.update(&record)?;
        self.append_terminal_event(
            run_id,
            &crate::executor::Event::RunCompleted {
                run_id: run_id.to_owned(),
                status: RunStatus::Cancelled,
                finished_at: now,
            },
        );
        Ok(ManagedParkedCancelOutcome::Cancelled)
    }

    /// Finalize `record` as `Failed` when it is stuck: `Pending` or
    /// `Running` with a recorded `runner_pid` whose process is no
    /// longer alive on this machine. This is the counterpart to
    /// [`cancel`](Self::cancel) for `cp serve`'s gate sweep and an
    /// operator's `workflow resume` — cancel is an
    /// operator-initiated terminal transition, this is a
    /// crash-recovery one (the process that was supposed to run the
    /// workflow died — killed, OOM'd, machine rebooted — without ever
    /// getting a chance to mark the run terminal itself), so it needs
    /// its own terminal-event append to avoid the same "Live Events
    /// spins forever" bug class as `cancel`/`expire_if_overdue`.
    ///
    /// A `runner_pid: None` run in `Pending`/`Running` is deliberately
    /// NOT reaped — that's the narrow window between a run being
    /// created and the runner process writing its own pid back, and
    /// treating it as orphaned would race a run that is in fact about
    /// to start. Only a *dead recorded pid* counts as orphaned.
    ///
    /// Returns `Ok(true)` when it reaped the run, `Ok(false)` as a
    /// no-op otherwise (including for `Paused` and any terminal
    /// status).
    ///
    /// `record` is what the caller listed earlier; the decision is made
    /// again from what the disk holds, under the run lock, so a cancel (or
    /// a pid hand-off) that landed since is preserved — never overwritten
    /// with `Failed`. `record` is brought up to date with the disk whenever
    /// the lock was taken; the two early returns on the caller's copy (not
    /// `Pending`/`Running`, or no dead recorded pid) touch neither the disk
    /// nor `record`. The wait blocks its thread: async callers go through
    /// [`RunStore::blocking`].
    pub fn reap_if_orphaned(
        &self,
        record: &mut RunRecord,
        now: DateTime<Utc>,
    ) -> Result<bool, RunStoreError> {
        if !matches!(record.status, RunStatus::Pending | RunStatus::Running) {
            return Ok(false);
        }
        if record.runner_pid.is_none_or(pid_is_running) {
            return Ok(false);
        }
        let _lock = self.lock_run_json(&record.id);
        let mut current = self.load(&record.id)?;
        let orphaned_pid = match current.status {
            RunStatus::Pending | RunStatus::Running => {
                current.runner_pid.filter(|pid| !pid_is_running(*pid))
            }
            _ => None,
        };
        let Some(pid) = orphaned_pid else {
            *record = current;
            return Ok(false);
        };
        // Called by both `cp serve`'s gate sweep and an operator's `workflow
        // resume`, so the reason names neither.
        let error = format!("runner process {pid} is no longer alive; run marked failed");
        let cause = rupu_transcript::StopCause::RunnerDied.record();
        self.finalize_failed(&mut current, error, Some(cause), now)?;
        *record = current;
        Ok(true)
    }

    /// Finalize a `Pending`/`Running` run `Failed` with `error`, for a
    /// runner that cannot make its own last write — its task panicked, and
    /// whoever watches the run's status (a printer attached to it, the CP)
    /// would otherwise wait on a `Running` that never ends. The orphan
    /// reaper's transition ([`reap_if_orphaned`](Self::reap_if_orphaned))
    /// for a runner whose process is still alive. Under the run lock, on
    /// the record as it is on disk: any other status — a cancel that
    /// landed, a gate the run parked at, a pause, a run already over — is
    /// kept, as is a run another runner has taken since
    /// ([`live_runner`](Self::live_runner): a resume that claimed it while
    /// this one was failing); nothing is written, and this is `Ok(false)`.
    /// The wait blocks its thread: async callers go through
    /// [`RunStore::blocking`].
    pub fn fail_in_flight(
        &self,
        run_id: &str,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, RunStoreError> {
        let _lock = self.lock_run_json(run_id);
        let mut current = self.load(run_id)?;
        if !matches!(current.status, RunStatus::Pending | RunStatus::Running)
            || self.live_runner(&current).is_some()
        {
            return Ok(false);
        }
        self.finalize_failed(&mut current, error.to_string(), None, now)?;
        Ok(true)
    }

    /// Finalize a known pre-body execution-admission failure. The invocation's
    /// local runner registration is still held, so `live_runner` cannot decide
    /// this case. Instead, the exact expected owner/status/pid must still match
    /// under the strict execution mutation lock and the lifetime owner lock
    /// must be free. An incumbent, changed owner, parked or terminal run is
    /// preserved. This never clears an execution cancellation barrier.
    ///
    /// The successful path appends the terminal `RunFailed` event itself.
    /// Async callers must use [`RunStore::blocking`]; lock waits are bounded.
    pub fn fail_unowned_execution(
        &self,
        expected: &RunRecord,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, RunStoreError> {
        #[cfg(not(unix))]
        {
            let _ = (expected, error, now);
            Ok(false)
        }
        #[cfg(unix)]
        {
            if !matches!(expected.status, RunStatus::Pending | RunStatus::Running) {
                return Ok(false);
            }
            let _run_lock = self.lock_run_json(&expected.id).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "cannot prove execution startup failure without the run lock",
                )
            })?;
            let proof =
                crate::execution_observation::RetryGuard::acquire(&self.run_dir(&expected.id))?;
            let mut current = proof.load()?;
            if current.id != expected.id
                || current.workspace_id != expected.workspace_id
                || current.started_at != expected.started_at
                || current.workflow_name != expected.workflow_name
                || current.workspace_path != expected.workspace_path
                || current.transcript_dir != expected.transcript_dir
                || current.status != expected.status
                || current.runner_pid != expected.runner_pid
                || !matches!(current.status, RunStatus::Pending | RunStatus::Running)
            {
                return Ok(false);
            }
            let _idle_owner = match proof.idle_owner(&current) {
                Ok(lock) => lock,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            self.finalize_failed(&mut current, error.to_string(), None, now)?;
            Ok(true)
        }
    }

    /// The `Failed` transition [`reap_if_orphaned`](Self::reap_if_orphaned)
    /// and [`fail_in_flight`](Self::fail_in_flight) make for a runner that
    /// is gone: status, finish time, error and its typed cause, no runner
    /// and no active step, written, then the terminal `RunFailed` event
    /// watchers end on. The caller holds the run lock and decided on
    /// `current` as it is on disk.
    fn finalize_failed(
        &self,
        current: &mut RunRecord,
        error: String,
        cause: Option<rupu_transcript::OutcomeRecord>,
        now: DateTime<Utc>,
    ) -> Result<(), RunStoreError> {
        current.status = RunStatus::Failed;
        current.finished_at = Some(now);
        current.error_message = Some(error.clone());
        current.cause = cause;
        current.runner_pid = None;
        current.active_step_id = None;
        current.active_step_kind = None;
        current.active_step_agent = None;
        current.active_step_transcript_path = None;
        self.update(current)?;
        self.append_terminal_event(
            &current.id,
            &crate::executor::Event::RunFailed {
                run_id: current.id.clone(),
                error,
                finished_at: now,
            },
        );
        Ok(())
    }

    /// Cooperatively pause a `Pending`/`Running` run: flips the persisted
    /// record to the non-terminal [`RunStatus::Paused`] so `POST
    /// /api/runs/:id/resume` (or `rupu workflow resume`, which also drives
    /// the manual-pause resume — see
    /// [`request_resume_approval`](Self::request_resume_approval)) can
    /// later continue it. `awaiting_step_id` is best-effort copied from
    /// `active_step_id` (if any) purely for observability — the actual
    /// resume-with-seed decision is driven by
    /// [`read_paused_seeds`](Self::read_paused_seeds), not this field.
    ///
    /// # Delivery
    ///
    /// This method only flips the *persisted* state; on its own it does not
    /// reach a running process. Genuine cooperative interruption is delivered
    /// by the callers that pair the status flip with a pause signal:
    ///
    /// * **Detached `cp serve` subprocess runs** — the connector's
    ///   `pause_run` additionally writes the pause marker
    ///   ([`set_pause_marker`](Self::set_pause_marker)). The `rupu workflow
    ///   run <id>` subprocess polls
    ///   [`pause_marker_path`](Self::pause_marker_path) (~every 250ms) and
    ///   trips its [`OrchestratorRunOpts::pause`](crate::runner::OrchestratorRunOpts::pause)
    ///   token, so the T2/T3 machinery stops the stream / lets the in-flight
    ///   tool finish / checkpoints at the next safe boundary. The subprocess
    ///   then re-writes the record as `Paused` with `runner_pid = None` — it
    ///   does **not** overwrite `Paused` with a terminal status.
    /// * **`InProcessExecutor`-driven runs (rupu-app)** — receive the live
    ///   cooperative signal directly via `WorkflowExecutor::pause`, whose
    ///   token is threaded into `run_workflow` (no marker needed).
    ///
    /// Both paths genuinely interrupt at the next safe boundary.
    ///
    /// The load → write runs under the run lock, so a cancel that lands
    /// while the pause is deciding is seen (refused as already terminal)
    /// and never overwritten with `Paused`. The wait blocks its thread:
    /// async callers go through [`RunStore::blocking`].
    pub fn pause(
        &self,
        run_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), PauseError> {
        let _lock = self.lock_run_json(run_id);
        let mut record = self.load(run_id).map_err(|e| match e {
            RunStoreError::NotFound(s) => PauseError::NotFound(s),
            other => PauseError::Store(other.to_string()),
        })?;
        // A standalone agent run (`rupu run <agent>`, recorded as
        // `agent:<name>`) has no pause boundary: its runner never polls the
        // pause marker, so flipping it to `Paused` would only lie while the
        // agent keeps running. Refuse before touching the record.
        if record.workflow_name.starts_with(AGENT_RUN_PREFIX) {
            return Err(PauseError::NotPausable(record.workflow_name));
        }
        match record.status {
            RunStatus::Completed
            | RunStatus::Failed
            | RunStatus::Rejected
            | RunStatus::Cancelled => return Err(PauseError::AlreadyTerminal(record.status)),
            RunStatus::Paused | RunStatus::AwaitingApproval => {
                return Err(PauseError::NotRunning(record.status))
            }
            RunStatus::Pending | RunStatus::Running => {}
        }
        record.status = RunStatus::Paused;
        record.awaiting_step_id = record.active_step_id.clone();
        record.awaiting_since = Some(now);
        self.update(&record)
            .map_err(|e| PauseError::Store(e.to_string()))?;
        Ok(())
    }

    fn paused_seed_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("paused_seed.json")
    }

    /// Persist the seed transcript for a run that paused mid-step
    /// (`PauseReason::Manual` landing inside a linear step's agent turn).
    /// A sidecar file (like `unit_checkpoints.jsonl`) rather than a
    /// `RunRecord` field, so adding it doesn't ripple through every
    /// `RunRecord { .. }` struct literal in the workspace. Written by
    /// `run_workflow`'s pause checkpoint; read + cleared by the resume
    /// path (`rupu workflow resume`) so the resumed run re-seeds the exact
    /// paused step instead of re-running it from scratch.
    pub fn write_paused_seed(&self, run_id: &str, seed: &[Message]) -> Result<(), RunStoreError> {
        write_atomic(&self.paused_seed_path(run_id), &serde_json::to_vec(seed)?)?;
        Ok(())
    }

    /// Read a persisted paused-step seed. Returns an empty `Vec` (not an
    /// error) when no sidecar file exists — the common case for a
    /// step-boundary pause or a run that never paused mid-step.
    pub fn read_paused_seed(&self, run_id: &str) -> Result<Vec<Message>, RunStoreError> {
        let path = self.paused_seed_path(run_id);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let body = std::fs::read(&path)?;
        Ok(serde_json::from_slice(&body)?)
    }

    fn paused_seeds_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("paused_seeds.json")
    }

    /// Persist the seed transcript of EVERY step that paused mid-turn
    /// (keyed by step id), with the skills it had loaded — a DAG run's
    /// manual-pause drain can catch several concurrent steps pausing at
    /// once, which the single
    /// [`write_paused_seed`](Self::write_paused_seed) sidecar (paired with
    /// `RunRecord.awaiting_step_id`) can't hold. `run_workflow` writes
    /// both: this one for [`read_paused_seeds`](Self::read_paused_seeds),
    /// the single primary seed for a binary that predates it.
    pub fn write_paused_seeds(
        &self,
        run_id: &str,
        steps: &[crate::runner::PausedStep],
    ) -> Result<(), RunStoreError> {
        let seeds: std::collections::BTreeMap<&str, StoredSeed> = steps
            .iter()
            .map(|ps| {
                (
                    ps.step_id.as_str(),
                    StoredSeed::Full {
                        seed_messages: ps.seed_messages.clone(),
                        loaded_skills: ps.loaded_skills.clone(),
                    },
                )
            })
            .collect();
        write_atomic(
            &self.paused_seeds_path(run_id),
            &serde_json::to_vec(&seeds)?,
        )?;
        Ok(())
    }

    /// Every persisted mid-turn seed, in step-id order. Prefers the
    /// multi-step `paused_seeds.json`; when absent (a run paused by a
    /// binary that predates it), falls back to the legacy single
    /// `paused_seed.json`, attributed to `legacy_step_id` (the record's
    /// `awaiting_step_id`). Empty — not an error — when neither exists, the
    /// common case for a step-boundary pause. A seed written before loaded
    /// skills were kept reads with none.
    pub fn read_paused_seeds(
        &self,
        run_id: &str,
        legacy_step_id: Option<&str>,
    ) -> Result<Vec<crate::runner::PausedStep>, RunStoreError> {
        let path = self.paused_seeds_path(run_id);
        if path.is_file() {
            let body = std::fs::read(&path)?;
            let seeds: std::collections::BTreeMap<String, StoredSeed> =
                serde_json::from_slice(&body)?;
            return Ok(seeds
                .into_iter()
                .map(|(step_id, seed)| {
                    let (seed_messages, loaded_skills) = match seed {
                        StoredSeed::Full {
                            seed_messages,
                            loaded_skills,
                        } => (seed_messages, loaded_skills),
                        StoredSeed::Bare(messages) => (messages, Vec::new()),
                    };
                    crate::runner::PausedStep {
                        step_id,
                        seed_messages,
                        loaded_skills,
                    }
                })
                .collect());
        }
        let seed = self.read_paused_seed(run_id)?;
        Ok(match legacy_step_id {
            Some(step_id) if !seed.is_empty() => vec![crate::runner::PausedStep {
                step_id: step_id.to_string(),
                seed_messages: seed,
                loaded_skills: Vec::new(),
            }],
            _ => Vec::new(),
        })
    }

    /// Best-effort remove the paused-step seed sidecars — both the legacy
    /// single seed and the multi-step map (idempotent — a missing file is
    /// not an error). Called once the seeds have been consumed by a resume,
    /// and defensively when a run reaches a terminal state, so a later
    /// unrelated pause never sees a stale seed.
    pub fn clear_paused_seed(&self, run_id: &str) -> Result<(), RunStoreError> {
        for path in [
            self.paused_seed_path(run_id),
            self.paused_seeds_path(run_id),
        ] {
            if path.is_file() {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// Path to the cooperative pause marker for a run: `<run_dir>/.pause`.
    ///
    /// This is the delivery channel for pausing a *detached* run process
    /// (the `rupu workflow run <id>` subprocess `cp serve` launches). That
    /// process cannot receive the executor's in-memory pause token, so it
    /// polls this marker instead: when the file appears it trips its own
    /// [`OrchestratorRunOpts::pause`](crate::runner::OrchestratorRunOpts::pause)
    /// token, which the T2/T3 cooperative-pause machinery honors at the next
    /// safe boundary. `RunStore` only *exposes the path* (and thin
    /// write/clear/exists helpers) — the poller that consumes it lives in
    /// the CLI, keeping the orchestrator ignorant of the file mechanism.
    pub fn pause_marker_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join(".pause")
    }

    /// Write the pause marker so a detached run process cooperatively pauses
    /// at its next safe boundary. Idempotent (re-writing an existing marker
    /// is fine).
    pub fn set_pause_marker(&self, run_id: &str) -> Result<(), RunStoreError> {
        let path = self.pause_marker_path(run_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, b"")?;
        Ok(())
    }

    /// Remove the pause marker (idempotent — a missing marker is not an
    /// error). Called at resume/re-launch so a resumed run does not
    /// immediately re-pause, and defensively when a run reaches a terminal
    /// state.
    pub fn clear_pause_marker(&self, run_id: &str) -> Result<(), RunStoreError> {
        let path = self.pause_marker_path(run_id);
        if path.is_file() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// True when the pause marker is present for this run.
    pub fn pause_marker_exists(&self, run_id: &str) -> bool {
        self.pause_marker_path(run_id).is_file()
    }
}

/// Errors produced by [`RunStore::pause`].
#[derive(Debug, thiserror::Error)]
pub enum PauseError {
    /// The run is already in a terminal state and cannot be paused.
    #[error("run is already terminal (`{}`)", .0.as_str())]
    AlreadyTerminal(RunStatus),
    /// The run isn't currently running (already paused, or awaiting a
    /// human approval decision) — nothing to cooperatively interrupt.
    #[error("run is `{}`; only a running run can be paused", .0.as_str())]
    NotRunning(RunStatus),
    #[error("run not found: {0}")]
    NotFound(String),
    /// The run is a standalone agent run (`agent:<name>`), not a workflow
    /// run: it has no pause boundary to stop at.
    #[error(
        "`{0}` is a standalone agent run, which has no pause boundary; \
         only workflow runs can be paused"
    )]
    NotPausable(String),
    #[error("store: {0}")]
    Store(String),
}

/// `RunRecord::workflow_name` prefix of a standalone agent run
/// (`rupu run <agent>` records `agent:<name>`).
pub const AGENT_RUN_PREFIX: &str = "agent:";

/// A store failure inside a locked pause (including a
/// [`RunStore::blocking`] task that did not complete) is reported as this
/// error, a missing run as `NotFound`.
impl From<RunStoreError> for PauseError {
    fn from(e: RunStoreError) -> Self {
        match e {
            RunStoreError::NotFound(id) => PauseError::NotFound(id),
            other => PauseError::Store(other.to_string()),
        }
    }
}

/// True when `pid` names a live process on this machine.
///
/// A `kill(pid, 0)` syscall (rustix's safe `test_kill_process` wrapper —
/// the workspace forbids `unsafe_code`, so libc is not an option): it
/// checks whether the pid is signallable without sending a signal.
///
/// This is a plain syscall, not a subprocess, so it is cheap enough to
/// call per-row on an unpaginated list path. It used to shell out to
/// `/bin/kill -0`, which cost a `fork`+`exec` per pid AND — because the
/// child inherited stdio — printed `kill: <pid>: No such process` onto
/// the `rupu cp serve` operator terminal for every dead pid probed. Both
/// problems are gone with the syscall; callers no longer need to ration
/// probes.
///
/// `EPERM` counts as alive: the process exists, we merely lack permission
/// to signal it. The old `/bin/kill` version reported that case as dead
/// (any non-zero exit was "dead"), which could reap a run that was in
/// fact still going. Only `ESRCH` — and any other error, conservatively —
/// means "no such process".
///
/// A zombie is not running ([`is_zombie`]): it has exited and only waits
/// for its parent to reap it, which a runner whose launcher died never gets
/// where PID 1 reaps nothing (a container whose entry point is not an init).
pub fn pid_is_running(pid: u32) -> bool {
    let Some(raw) = rustix_pid(pid) else {
        return false;
    };
    match rustix::process::test_kill_process(raw) {
        Ok(()) | Err(rustix::io::Errno::PERM) => !is_zombie(pid),
        Err(_) => false,
    }
}

/// Whether `pid` has exited but has not been reaped: `/proc/<pid>/stat`
/// state `Z`, or `X` while it is being torn down. `kill(pid, 0)` succeeds
/// for a zombie. Always `false` off Linux, where the supported inits reap.
#[cfg(target_os = "linux")]
pub fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            // The state is the first field after the parenthesised command
            // name, which may itself contain `)`, so split on the LAST one.
            let (_, rest) = stat.rsplit_once(')')?;
            rest.trim_start().chars().next()
        })
        .is_some_and(|state| state == 'Z' || state == 'X')
}

#[cfg(not(target_os = "linux"))]
pub fn is_zombie(_pid: u32) -> bool {
    false
}

/// Send SIGTERM to `pid`. Returns whether the signal was delivered.
///
/// Never signals this process. A recorded pid equal to our own is always a
/// corrupt state — a bug that wrote the wrong pid, or an OS pid recycled
/// onto us — and honoring it makes rupu SIGTERM itself mid-command (inside
/// `rupu cp serve` that means killing the web server, the resume worker
/// and every in-flight resume at once). Refusing is strictly better than
/// obeying: callers read `false` as "could not terminate" and move on.
pub fn terminate_pid(pid: u32) -> bool {
    if pid == std::process::id() {
        tracing::warn!(
            pid,
            "refusing to terminate this process: a recorded pid matched our own"
        );
        return false;
    }
    let Some(pid) = rustix_pid(pid) else {
        return false;
    };
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok()
}

/// Convert a recorded `u32` pid into a rustix [`Pid`].
///
/// `None` for anything that cannot be a real pid — 0 (which would mean
/// "our whole process group" to `kill(2)`, never what a recorded
/// `runner_pid` means) and anything past `i32::MAX`. Tests use `u32::MAX`
/// as the canonical never-alive pid and land here.
fn rustix_pid(pid: u32) -> Option<rustix::process::Pid> {
    rustix::process::Pid::from_raw(i32::try_from(pid).ok()?)
}

/// Every `run.json` parse, process-wide (CP endpoints, the resume worker and
/// the gate sweep all list the same store over and over), reused while the
/// file is unchanged on disk.
fn record_cache() -> &'static FileCache<RunRecord> {
    static CACHE: std::sync::OnceLock<FileCache<RunRecord>> = std::sync::OnceLock::new();
    CACHE.get_or_init(FileCache::default)
}

/// Every `run_envelope.json` parse, process-wide (run lists ask each run).
fn envelope_cache() -> &'static FileCache<RunEnvelope> {
    static CACHE: std::sync::OnceLock<FileCache<RunEnvelope>> = std::sync::OnceLock::new();
    CACHE.get_or_init(FileCache::default)
}

/// The run record at `path`: `Ok(None)` when there is no `run.json` there.
/// Statted on every call; read and parsed only when it changed since the
/// last read, so listing thousands of finished runs costs a `stat` each, not
/// an `open`.
fn read_record(
    path: &Path,
) -> Result<Option<std::sync::Arc<RunRecord>>, FileCacheError<serde_json::Error>> {
    record_cache().read(path, |body| serde_json::from_slice::<RunRecord>(body))
}

/// Atomic write: write to `path.tmp`, then rename. POSIX rename is
/// atomic within a directory, so a crash mid-write leaves either the
/// previous coherent file or no `.tmp` (which a future write
/// overwrites) — never a half-written `run.json`.
fn write_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The codename stamped on a transcript's first-line `RunStart`, if any.
fn transcript_codename(path: &Path) -> Option<String> {
    let mut events = rupu_transcript::JsonlReader::iter(path).ok()?;
    match events.next() {
        Some(Ok(rupu_transcript::Event::RunStart { codename, .. })) => codename,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W7: a process child's `dispatch_started` names no transcript the
    /// usage fold should find (the root's ledger rows do); a sub-agent's
    /// still does, and an event from before `kind` existed is a sub-agent.
    #[test]
    fn only_a_subagents_dispatch_started_is_a_known_transcript() {
        let line = |kind: Option<&str>| {
            let mut v = serde_json::json!({
                "type": "dispatch_started",
                "run_id": "r",
                "sub_run_id": "c",
                "agent": "a",
                "transcript_path": "/t/c.jsonl",
            });
            if let Some(k) = kind {
                v["kind"] = serde_json::json!(k);
            }
            v.to_string()
        };
        assert!(known_transcript_from_event_line(&line(None)).is_some());
        assert!(known_transcript_from_event_line(&line(Some("subagent"))).is_some());
        assert!(known_transcript_from_event_line(&line(Some("agent"))).is_none());
        assert!(known_transcript_from_event_line(&line(Some("workflow"))).is_none());
    }
    use chrono::Utc;
    use rupu_runtime::{
        ArtifactKind, ArtifactManifest, ArtifactRef, ExecutionRequest, RepoBinding, RunContext,
        RunEnvelope, RunKind, RunTrigger, RunTriggerSource, WorkflowBinding,
    };
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    #[test]
    fn paused_status_serializes_and_is_non_terminal() {
        assert_eq!(RunStatus::Paused.as_str(), "paused");
        // round-trip through the record's serde
        let j = serde_json::to_string(&RunStatus::Paused).unwrap();
        let back: RunStatus = serde_json::from_str(&j).unwrap();
        assert_eq!(back, RunStatus::Paused);
        assert!(!RunStatus::Paused.is_terminal());
    }

    fn sample_record(id: &str) -> RunRecord {
        RunRecord {
            customer: None,
            id: id.into(),
            workflow_name: "investigate-then-fix".into(),
            status: RunStatus::Pending,
            inputs: BTreeMap::from([("prompt".into(), "fix x".into())]),
            event: None,
            workspace_id: "ws_1".into(),
            workspace_path: PathBuf::from("/tmp/proj"),
            transcript_dir: PathBuf::from("/tmp/proj/.rupu/transcripts"),
            started_at: Utc::now(),
            finished_at: None,
            error_message: None,
            awaiting: Vec::new(),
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
            final_output: None,
            loop_progress: BTreeMap::new(),
            gate_decisions: Vec::new(),
            system_prompt_suffix: None,
            codename: None,
            cause: None,
        }
    }

    fn sample_step_result(step_id: &str) -> StepResultRecord {
        StepResultRecord {
            run_outcome: None,
            step_id: step_id.into(),
            run_id: format!("run_step_{step_id}"),
            transcript_path: PathBuf::from(format!("/tmp/{step_id}.jsonl")),
            output: format!("output of {step_id}"),
            success: true,
            skipped: false,
            rendered_prompt: format!("prompt for {step_id}"),
            kind: StepKind::Linear,
            items: Vec::new(),
            findings: Vec::new(),
            iterations: 0,
            resolved: true,
            finished_at: Utc::now(),
            loop_iteration: None,
            host: None,
            codename: None,
            cause: None,
            error: None,
            started_at: None,
        }
    }

    fn sample_envelope(run_id: &str) -> RunEnvelope {
        RunEnvelope {
            version: RunEnvelope::VERSION,
            run_id: run_id.into(),
            kind: RunKind::WorkflowRun,
            workflow: WorkflowBinding {
                name: "investigate-then-fix".into(),
                source_path: PathBuf::from(".rupu/workflows/investigate-then-fix.yaml"),
                fingerprint: "sha256:abc123".into(),
            },
            repo: Some(RepoBinding {
                repo_ref: Some("github:Section9Labs/rupu".into()),
                project_root: Some(PathBuf::from("/tmp/proj")),
                workspace_id: "ws_1".into(),
                workspace_path: PathBuf::from("/tmp/proj"),
            }),
            trigger: RunTrigger {
                source: RunTriggerSource::WorkflowCli,
                wake_id: None,
                event_id: None,
            },
            inputs: BTreeMap::from([("prompt".into(), "fix x".into())]),
            context: Some(RunContext {
                issue_ref: None,
                target: None,
                event_present: false,
                issue_present: false,
            }),
            execution: ExecutionRequest {
                backend: Some("local_checkout".into()),
                permission_mode: "bypass".into(),
                workspace_strategy: Some("in_place_checkout".into()),
                strict_templates: false,
                attach_ui: false,
            },
            autoflow: None,
            correlation: None,
            worker: None,
        }
    }

    #[test]
    fn create_with_existing_id_returns_already_exists() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("evt-triage-github-12345");
        let yaml = "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n";

        // First create succeeds.
        store.create(rec.clone(), yaml).unwrap();
        // Second create with the same id returns AlreadyExists.
        let err = store.create(rec.clone(), yaml).unwrap_err();
        assert!(matches!(err, RunStoreError::AlreadyExists(id) if id == "evt-triage-github-12345"));
    }

    #[test]
    fn create_persists_run_json_and_workflow_snapshot() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_01HX");
        let yaml = "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n";
        store.create(rec.clone(), yaml).unwrap();

        // run.json round-trips
        let loaded = store.load(&rec.id).unwrap();
        assert_eq!(loaded.id, rec.id);
        assert_eq!(loaded.status, RunStatus::Pending);
        assert_eq!(loaded.workflow_name, "investigate-then-fix");

        // workflow snapshot round-trips
        let snap = store.read_workflow_snapshot(&rec.id).unwrap();
        assert_eq!(snap, yaml);
    }

    #[test]
    fn write_and_read_run_envelope_round_trip() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let envelope = sample_envelope("run_env_01");

        store
            .write_run_envelope(&envelope.run_id, &envelope)
            .unwrap();
        let loaded = store.read_run_envelope(&envelope.run_id).unwrap();
        assert_eq!(loaded, envelope);
    }

    #[test]
    fn read_run_envelope_cached_none_when_missing_and_value_when_present() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let rec = sample_record("run_env_cached");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        assert!(store.read_run_envelope_cached(&rec.id).unwrap().is_none());

        // An envelope is written before its run record exists.
        let with_env = sample_record("run_env_cached_present");
        let envelope = sample_envelope(&with_env.id);
        store.write_run_envelope(&with_env.id, &envelope).unwrap();
        store.create(with_env.clone(), SAMPLE_YAML).unwrap();
        let got = store
            .read_run_envelope_cached(&with_env.id)
            .unwrap()
            .expect("present");
        assert_eq!(got.run_id, with_env.id);
        assert_eq!(*got, envelope);
    }

    #[test]
    fn read_run_envelope_cached_errors_on_garbage() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let rec = sample_record("run_env_garbage");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        std::fs::write(store.run_envelope_path(&rec.id), b"{not json").unwrap();
        assert!(store.read_run_envelope_cached(&rec.id).is_err());
    }

    #[test]
    fn customer_dir_round_trips_and_is_none_when_absent() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        assert!(matches!(
            store.write_customer_dir("run_cd_01", Path::new("/srv/repo")),
            Err(RunStoreError::NotFound(_))
        ));
        let envelope = sample_envelope("run_cd_01");
        store
            .write_run_envelope(&envelope.run_id, &envelope)
            .unwrap();
        assert_eq!(store.read_customer_dir("run_cd_01").unwrap(), None);
        store
            .write_customer_dir("run_cd_01", Path::new("/srv/my repo"))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(store.customer_dir_path("run_cd_01")).unwrap(),
            "/srv/my repo\n"
        );
        assert_eq!(
            store.read_customer_dir("run_cd_01").unwrap(),
            Some(PathBuf::from("/srv/my repo"))
        );
    }

    #[test]
    fn exists_finds_active_and_archived_runs_without_a_scan() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));

        let mut active = sample_record("run_exists_active");
        active.status = RunStatus::Running;
        store.create(active.clone(), "x").unwrap();

        let mut archived = sample_record("run_exists_archived");
        archived.status = RunStatus::Completed;
        store.create(archived.clone(), "x").unwrap();
        store.archive(&archived.id).unwrap();

        assert!(
            store.exists(&active.id),
            "an active run's exact id must be found"
        );
        assert!(
            store.exists(&archived.id),
            "an archived run's exact id must still be found — the fast path \
             must not make an archived run unreachable"
        );
        assert!(
            !store.exists("run_does_not_exist"),
            "an unknown id must report false, not panic or false-positive"
        );
    }

    #[test]
    fn write_run_envelope_rejects_existing_run_id() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("evt-triage-github-12345");
        let envelope = sample_envelope(&rec.id);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store.write_run_envelope(&rec.id, &envelope).unwrap_err();
        assert!(matches!(err, RunStoreError::AlreadyExists(id) if id == rec.id));
    }

    #[test]
    fn write_and_read_artifact_manifest_round_trip() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_artifacts_01");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let manifest = ArtifactManifest {
            version: ArtifactManifest::VERSION,
            run_id: rec.id.clone(),
            backend_id: "local_worktree".into(),
            worker_id: Some("worker_local_cli".into()),
            generated_at: Utc::now().to_rfc3339(),
            artifacts: vec![ArtifactRef {
                id: "art_run".into(),
                kind: ArtifactKind::RunRecord,
                name: "run-record".into(),
                producer: "run".into(),
                local_path: Some(PathBuf::from("/tmp/run.json")),
                uri: None,
                inline_json: None,
            }],
        };

        let written = store.write_artifact_manifest(&rec.id, &manifest).unwrap();
        assert_eq!(written, store.artifact_manifest_path(&rec.id));

        let loaded = store.read_artifact_manifest(&rec.id).unwrap();
        assert_eq!(loaded, manifest);
    }

    #[test]
    fn update_flips_status_and_persists() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_02");
        store
            .create(
                rec.clone(),
                "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n",
            )
            .unwrap();

        let mut updated = rec.clone();
        updated.status = RunStatus::Running;
        store.update(&updated).unwrap();
        assert_eq!(store.load(&rec.id).unwrap().status, RunStatus::Running);

        updated.status = RunStatus::Completed;
        updated.finished_at = Some(Utc::now());
        store.update(&updated).unwrap();
        let loaded = store.load(&rec.id).unwrap();
        assert_eq!(loaded.status, RunStatus::Completed);
        assert!(loaded.finished_at.is_some());
        assert!(loaded.status.is_terminal());
    }

    #[test]
    fn find_instance_matches_items_and_sub_runs() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_fi");
        store
            .create(
                rec.clone(),
                "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n",
            )
            .unwrap();
        let mut step = sample_step_result("a");
        step.codename = Some("jade-reef/heron".into());
        step.items.push(ItemResultRecord {
            index: 0,
            item: serde_json::Value::Null,
            sub_id: "s0".into(),
            rendered_prompt: String::new(),
            run_id: "run_U".into(),
            transcript_path: PathBuf::from("/u.jsonl"),
            output: String::new(),
            success: true,
            is_fixer: false,
            codename: Some("jade-reef/numbat#2".into()),
            cause: None,
            error: None,
        });
        store.append_step_result(&rec.id, &step).unwrap();
        assert_eq!(
            store.find_instance(&rec.id, "jade-reef/heron").unwrap(),
            Some(("run_step_a".to_string(), PathBuf::from("/tmp/a.jsonl")))
        );
        assert_eq!(
            store.find_instance(&rec.id, "jade-reef/numbat#2").unwrap(),
            Some(("run_U".to_string(), PathBuf::from("/u.jsonl")))
        );
        assert_eq!(
            store.find_instance(&rec.id, "jade-reef/ferret#9").unwrap(),
            None
        );

        // Real layout, no events.jsonl: a sub-agent dispatched by the STEP
        // agent lives under the step's agent run id, a grandchild under
        // its dispatching sub-run's id, and one dispatched by a fan-out
        // unit under that unit's run id.
        let child = write_sub_transcript(
            tmp.path(),
            "run_step_a",
            "sub_A",
            "jade-reef/heron>ferret#1",
        );
        let grandchild = write_sub_transcript(
            tmp.path(),
            "sub_A",
            "sub_B",
            "jade-reef/heron>ferret#1>lynx#1",
        );
        let unit_child =
            write_sub_transcript(tmp.path(), "run_U", "sub_C", "jade-reef/numbat#2>lynx#1");
        assert!(!store.events_path(&rec.id).exists());
        assert_eq!(
            store
                .find_instance(&rec.id, "jade-reef/heron>ferret#1")
                .unwrap(),
            Some(("sub_A".to_string(), child))
        );
        assert_eq!(
            store
                .find_instance(&rec.id, "jade-reef/heron>ferret#1>lynx#1")
                .unwrap(),
            Some(("sub_B".to_string(), grandchild))
        );
        assert_eq!(
            store
                .find_instance(&rec.id, "jade-reef/numbat#2>lynx#1")
                .unwrap(),
            Some(("sub_C".to_string(), unit_child))
        );
    }

    /// With an `events.jsonl`, a `DispatchStarted` / `AgentStarted` codename
    /// resolves straight to the event's own id + transcript path — no
    /// directory walk needed (the path here exists nowhere on disk).
    #[test]
    fn find_instance_reads_dispatch_and_agent_started_events() {
        use crate::executor::{Event as OrchEvent, EventSink, JsonlSink};
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_ev");
        store
            .create(
                rec.clone(),
                "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n",
            )
            .unwrap();
        let sink = JsonlSink::create(&store.events_path(&rec.id)).unwrap();
        sink.emit(
            &rec.id,
            &OrchEvent::AgentStarted {
                run_id: rec.id.clone(),
                step_id: "a".into(),
                unit_index: None,
                codename: Some("jade-reef/heron".into()),
                agent: "a".into(),
                provider: None,
                model: None,
                agent_run_id: "run_step_a".into(),
                transcript_path: PathBuf::from("/x/a.jsonl"),
            },
        );
        sink.emit(
            &rec.id,
            &OrchEvent::DispatchStarted {
                run_id: rec.id.clone(),
                sub_run_id: "sub_Z".into(),
                kind: "subagent".into(),
                agent: Some("lynx".into()),
                transcript_path: PathBuf::from("/x/sub_Z.jsonl"),
                codename: Some("jade-reef/heron>lynx#1>ferret#2".into()),
                provider: None,
                model: None,
            },
        );
        assert_eq!(
            store.find_instance(&rec.id, "jade-reef/heron").unwrap(),
            Some(("run_step_a".to_string(), PathBuf::from("/x/a.jsonl")))
        );
        assert_eq!(
            store
                .find_instance(&rec.id, "jade-reef/heron>lynx#1>ferret#2")
                .unwrap(),
            Some(("sub_Z".to_string(), PathBuf::from("/x/sub_Z.jsonl")))
        );
        assert_eq!(
            store
                .find_instance(&rec.id, "jade-reef/heron>lynx#2")
                .unwrap(),
            None
        );
    }

    /// A standalone run (no step records, no events.jsonl): its
    /// grandchild nests under the child's own id.
    #[test]
    fn find_instance_walks_standalone_grandchildren() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        write_sub_transcript(tmp.path(), "run_solo", "sub_A", "moss-fen/otter>lynx#1");
        let gc = write_sub_transcript(tmp.path(), "sub_A", "sub_B", "moss-fen/otter>lynx#1>wren#1");
        assert_eq!(
            store
                .find_instance("run_solo", "moss-fen/otter>lynx#1>wren#1")
                .unwrap(),
            Some(("sub_B".to_string(), gc))
        );
    }

    fn write_sub_transcript(root: &Path, parent: &str, sub: &str, codename: &str) -> PathBuf {
        let dir = root.join(parent).join("sub").join(sub);
        std::fs::create_dir_all(&dir).unwrap();
        let tp = dir.join("transcript.jsonl");
        let start = rupu_transcript::Event::RunStart {
            run_id: sub.into(),
            workspace_id: "w".into(),
            agent: "x".into(),
            provider: "p".into(),
            model: "m".into(),
            started_at: Utc::now(),
            mode: rupu_transcript::RunMode::Bypass,
            schema: None,
            system_prompt: None,
            codename: Some(codename.into()),
            customer: None,
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        };
        std::fs::write(&tp, format!("{}\n", serde_json::to_string(&start).unwrap())).unwrap();
        tp
    }

    #[test]
    fn append_and_read_step_results_round_trip() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_03");
        store
            .create(
                rec.clone(),
                "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n",
            )
            .unwrap();

        store
            .append_step_result(&rec.id, &sample_step_result("a"))
            .unwrap();
        store
            .append_step_result(&rec.id, &sample_step_result("b"))
            .unwrap();

        let rows = store.read_step_results(&rec.id).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].step_id, "a");
        assert_eq!(rows[1].step_id, "b");
    }

    /// I-39: an OLDER binary reading a `step_results.jsonl` row a NEWER
    /// binary wrote with a `kind` this binary doesn't recognize must not
    /// silently drop the whole row — `StepKind`'s `#[serde(other)]` catch-
    /// all downgrades only the kind label to `Unknown`, while every other
    /// field (crucially `output`, since losing it means a resumed run
    /// silently loses a prior step's result and re-runs it) still
    /// deserializes normally. Pre-fix (`StepKind` had no `#[serde(other)]`
    /// variant), this row failed `StepResultRecord` deserialization
    /// entirely and `read_step_results`'s `if let Ok(rec) = ...` silently
    /// dropped it — this test would see only 1 row, not 2, and the
    /// `future_step` output would be gone.
    #[test]
    fn unknown_kind_row_still_deserializes_and_preserves_output() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_unknown_kind");
        store
            .create(
                rec.clone(),
                "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n",
            )
            .unwrap();

        // A normal row, exactly like any other step result on disk today.
        store
            .append_step_result(&rec.id, &sample_step_result("a"))
            .unwrap();

        // A row shaped like a FUTURE binary's step_result — same fields as
        // `sample_step_result`, but `kind` is a string this binary's
        // `StepKind` enum has never heard of. Written directly to the
        // JSONL file (not via `append_step_result`, which only ever
        // constructs a real `StepKind`) to simulate exactly what
        // `read_step_results` faces on disk.
        let future_row = serde_json::json!({
            "step_id": "future_step",
            "run_id": "run_step_future_step",
            "transcript_path": "/tmp/future_step.jsonl",
            "output": "future output survives",
            "success": true,
            "skipped": false,
            "rendered_prompt": "prompt for future_step",
            "kind": "some_future_kind",
            "items": [],
            "findings": [],
            "iterations": 0,
            "resolved": true,
            "finished_at": Utc::now().to_rfc3339(),
        });
        let path = store.step_results_log(&rec.id);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        writeln!(f, "{}", future_row).unwrap();

        let rows = store.read_step_results(&rec.id).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "the unknown-kind row must NOT be silently dropped: {rows:?}"
        );
        let future = rows
            .iter()
            .find(|r| r.step_id == "future_step")
            .expect("future_step row must be present");
        assert_eq!(future.kind, StepKind::Unknown);
        assert_eq!(
            future.output, "future output survives",
            "the output is the actual harm if this row were dropped — it must survive"
        );
        assert!(future.success);
    }

    #[test]
    fn append_and_read_unit_checkpoints_round_trip() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_units");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let cp0 = UnitCheckpoint {
            step_id: "review_each".into(),
            index: 0,
            item: serde_json::json!("a.rs"),
            run_id: "run_unit_a".into(),
            transcript_path: PathBuf::from("/tmp/a.jsonl"),
            output: "reviewed a".into(),
            success: true,
            finished_at: Utc::now(),
            host: None,
            codename: None,
            cause: None,
            error: None,
        };
        let cp1 = UnitCheckpoint {
            step_id: "review_each".into(),
            index: 1,
            item: serde_json::json!("b.rs"),
            run_id: "run_unit_b".into(),
            transcript_path: PathBuf::from("/tmp/b.jsonl"),
            output: String::new(),
            success: false,
            finished_at: Utc::now(),
            host: None,
            codename: None,
            cause: None,
            error: None,
        };
        store.append_unit_checkpoint(&rec.id, &cp0).unwrap();
        store.append_unit_checkpoint(&rec.id, &cp1).unwrap();

        let rows = store.read_unit_checkpoints(&rec.id).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].index, 0);
        assert!(rows[0].success);
        assert_eq!(rows[0].item, serde_json::json!("a.rs"));
        assert_eq!(rows[1].index, 1);
        assert!(!rows[1].success);
    }

    #[test]
    fn read_unit_checkpoints_missing_file_is_empty() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        // No run created, no file on disk.
        let rows = store.read_unit_checkpoints("never_ran").unwrap();
        assert!(rows.is_empty());
    }

    #[test]
    fn attempts_round_trip_in_append_order() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let rec = sample_record("run_att");
        store.create(rec.clone(), "x").unwrap();
        for (i, idx) in [Some(0usize), Some(1), None].into_iter().enumerate() {
            store
                .append_attempt(
                    &rec.id,
                    &AttemptRecord {
                        v: 1,
                        step_id: "s".into(),
                        unit_index: idx,
                        sub_id: None,
                        agent_run_id: format!("run_a{i}"),
                        transcript_path: format!("/t/{i}.jsonl").into(),
                        host: None,
                        continued_from: None,
                        started_at: Utc::now(),
                    },
                )
                .unwrap();
        }
        let got = store.read_attempts(&rec.id).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[2].unit_index, None);
        assert!(store.read_attempts("run_missing").unwrap().is_empty());
    }

    #[test]
    fn list_returns_runs_newest_first() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        // Create two runs with explicit started_at gaps.
        let mut r1 = sample_record("run_a");
        r1.started_at = Utc::now() - chrono::Duration::seconds(10);
        let mut r2 = sample_record("run_b");
        r2.started_at = Utc::now();
        store.create(r1.clone(), "x").unwrap();
        store.create(r2.clone(), "x").unwrap();

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 2);
        // Newest first.
        assert_eq!(listed[0].id, r2.id);
        assert_eq!(listed[1].id, r1.id);
    }

    #[test]
    fn list_skips_malformed_run_json() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        // Valid run.
        let r1 = sample_record("run_ok");
        store.create(r1.clone(), "x").unwrap();
        // Hand-crafted broken run dir.
        let bad_dir = tmp.path().join("run_broken");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("run.json"), "not json").unwrap();

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1, "broken run dir should be skipped");
        assert_eq!(listed[0].id, "run_ok");
    }

    /// `run.json` parses are reused across calls, so every write path must
    /// still show through `list` and `load`: an update, a hand overwrite, a
    /// file turned garbage, and a deleted run.
    #[test]
    fn list_and_load_see_every_rewrite_and_removal() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_rw");
        store.create(rec.clone(), "x").unwrap();
        for _ in 0..2 {
            assert_eq!(store.list().unwrap()[0].status, RunStatus::Pending);
        }

        rec.status = RunStatus::Running;
        store.update(&rec).unwrap();
        assert_eq!(store.list().unwrap()[0].status, RunStatus::Running);
        assert_eq!(store.load("run_rw").unwrap().status, RunStatus::Running);

        rec.status = RunStatus::Failed;
        let json = tmp.path().join("run_rw").join("run.json");
        std::fs::write(&json, serde_json::to_vec_pretty(&rec).unwrap()).unwrap();
        assert_eq!(store.load("run_rw").unwrap().status, RunStatus::Failed);

        std::fs::write(&json, "not json").unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(matches!(store.load("run_rw"), Err(RunStoreError::Json(_))));

        std::fs::remove_dir_all(tmp.path().join("run_rw")).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(matches!(
            store.load("run_rw"),
            Err(RunStoreError::NotFound(_))
        ));
    }

    #[test]
    fn load_unknown_run_returns_not_found() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let err = store.load("does_not_exist").unwrap_err();
        assert!(matches!(err, RunStoreError::NotFound(_)));
    }

    #[test]
    fn expire_if_overdue_does_nothing_when_not_paused() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_a");
        rec.status = RunStatus::Running;
        store.create(rec.clone(), "x").unwrap();
        let mut loaded = rec;
        let flipped = store
            .expire_if_overdue(&mut loaded, Utc::now(), None)
            .unwrap();
        assert!(flipped.is_none());
        assert_eq!(loaded.status, RunStatus::Running);
    }

    #[test]
    fn expire_if_overdue_does_nothing_when_no_expires_at() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_a");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(Utc::now() - chrono::Duration::days(30));
        // expires_at intentionally None: timeout not configured.
        store.create(rec.clone(), "x").unwrap();
        let mut loaded = rec;
        let flipped = store
            .expire_if_overdue(&mut loaded, Utc::now(), None)
            .unwrap();
        assert!(flipped.is_none(), "no timeout configured → never expires");
        assert_eq!(loaded.status, RunStatus::AwaitingApproval);
    }

    #[test]
    fn expire_if_overdue_does_nothing_when_within_window() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_a");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now);
        rec.expires_at = Some(now + chrono::Duration::seconds(60));
        store.create(rec.clone(), "x").unwrap();
        let mut loaded = rec;
        let flipped = store.expire_if_overdue(&mut loaded, now, None).unwrap();
        assert!(flipped.is_none());
        assert_eq!(loaded.status, RunStatus::AwaitingApproval);
    }

    #[test]
    fn expire_if_overdue_flips_status_and_persists_when_past_deadline() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_a");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store.create(rec.clone(), "x").unwrap();

        let mut loaded = rec;
        let flipped = store.expire_if_overdue(&mut loaded, now, None).unwrap();
        assert_eq!(flipped, Some(TimeoutAction::Fail));
        assert_eq!(loaded.status, RunStatus::Failed);
        assert!(loaded.finished_at.is_some());
        let msg = loaded.error_message.as_deref().unwrap();
        assert!(msg.contains("approval expired"));
        assert!(msg.contains("deploy"));
        assert!(loaded.expires_at.is_none(), "cleared after flip");
        // Persisted to disk too.
        let reloaded = store.load("run_a").unwrap();
        assert_eq!(reloaded.status, RunStatus::Failed);
    }

    #[test]
    fn expire_if_overdue_on_timeout_fail_is_same_as_default() {
        // on_timeout: fail is spelled out explicitly here (vs the
        // `None` default exercised above) — same body, same outcome.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_fail_explicit");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store.create(rec.clone(), "x").unwrap();

        let mut loaded = rec;
        let flipped = store
            .expire_if_overdue(&mut loaded, now, Some(TimeoutAction::Fail))
            .unwrap();
        assert_eq!(flipped, Some(TimeoutAction::Fail));
        assert_eq!(loaded.status, RunStatus::Failed);
    }

    #[test]
    fn expire_if_overdue_on_timeout_approve_leaves_record_untouched() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_timeout_approve");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.approval_prompt = Some("ok?".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store.create(rec.clone(), "x").unwrap();

        let mut loaded = rec.clone();
        let outcome = store
            .expire_if_overdue(&mut loaded, now, Some(TimeoutAction::Approve))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Approve));
        // Nothing mutated: still AwaitingApproval, no error_message,
        // pause fields intact — the caller resumes exactly like an
        // operator approve.
        assert_eq!(loaded.status, RunStatus::AwaitingApproval);
        assert!(loaded.error_message.is_none());
        assert!(loaded.finished_at.is_none());
        assert_eq!(loaded.awaiting_step_id, rec.awaiting_step_id);
        assert_eq!(loaded.approval_prompt, rec.approval_prompt);
        assert_eq!(loaded.expires_at, rec.expires_at);
        // Not persisted either — no update() call happened.
        let reloaded = store.load("run_timeout_approve").unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
    }

    #[test]
    fn expire_if_overdue_on_timeout_reject_flips_rejected_with_terminal_event() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_timeout_reject");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store.create(rec.clone(), "x").unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_if_overdue(&mut loaded, now, Some(TimeoutAction::Reject))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Reject));
        assert_eq!(loaded.status, RunStatus::Rejected);
        assert!(loaded.finished_at.is_some());
        let msg = loaded.error_message.as_deref().unwrap();
        assert!(msg.contains("approval expired"), "msg: {msg}");
        assert!(loaded.expires_at.is_none());
        // Persisted to disk too.
        let reloaded = store.load("run_timeout_reject").unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);

        match last_event(&store, "run_timeout_reject") {
            crate::executor::Event::RunCompleted { run_id, status, .. } => {
                assert_eq!(run_id, "run_timeout_reject");
                assert_eq!(status, RunStatus::Rejected);
            }
            other => panic!("expected RunCompleted(rejected), got {other:?}"),
        }
    }

    /// Confirmed-latent bug from 5b-1 review: on the timeout Fail/Reject
    /// terminal paths, `record.awaiting` must end up empty IN SYNC with
    /// the compat fields — before this fix, those two arms cleared only
    /// the compat fields, leaving a populated `awaiting` set (the real
    /// shape `run_workflow`'s Approval-pause handling persists post-5b-1)
    /// disagreeing with `awaiting_step_id: None` on a terminal record: a
    /// phantom parked gate, invisible only because every reader still
    /// used the compat fields. The pre-existing timeout tests never
    /// caught this because they build a legacy record (`awaiting: []`,
    /// only the compat fields set) directly rather than the populated-set
    /// shape a real batch-park produces — this helper simulates THAT
    /// shape.
    fn awaiting_set_record_for_timeout(id: &str, now: DateTime<Utc>) -> RunRecord {
        let mut rec = sample_record(id);
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting = vec![AwaitingGate {
            step_id: "deploy".into(),
            prompt: Some("ok?".into()),
            since: now - chrono::Duration::seconds(120),
            expires_at: Some(now - chrono::Duration::seconds(30)),
        }];
        rec.sync_awaiting_compat();
        rec
    }

    #[test]
    fn expire_if_overdue_on_timeout_fail_clears_awaiting_set_in_sync_with_compat_fields() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = awaiting_set_record_for_timeout("run_timeout_fail_sync", now);
        let run_id = rec.id.clone();
        store.create(rec.clone(), "x").unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_if_overdue(&mut loaded, now, Some(TimeoutAction::Fail))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Fail));
        assert_eq!(loaded.status, RunStatus::Failed);
        // `awaiting` and the compat fields must AGREE — both empty.
        assert!(
            loaded.awaiting.is_empty(),
            "phantom parked gate on a Failed record: {:?}",
            loaded.awaiting
        );
        assert!(loaded.awaiting_step_id.is_none());
        assert!(loaded.approval_prompt.is_none());
        assert!(loaded.awaiting_since.is_none());
        assert!(loaded.expires_at.is_none());
        // Persisted to disk too — not just the in-memory `loaded`.
        let reloaded = store.load(&run_id).unwrap();
        assert!(reloaded.awaiting.is_empty());
        assert!(reloaded.awaiting_step_id.is_none());
    }

    #[test]
    fn expire_if_overdue_on_timeout_reject_clears_awaiting_set_in_sync_with_compat_fields() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = awaiting_set_record_for_timeout("run_timeout_reject_sync", now);
        let run_id = rec.id.clone();
        store.create(rec.clone(), "x").unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_if_overdue(&mut loaded, now, Some(TimeoutAction::Reject))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Reject));
        assert_eq!(loaded.status, RunStatus::Rejected);
        assert!(
            loaded.awaiting.is_empty(),
            "phantom parked gate on a Rejected record: {:?}",
            loaded.awaiting
        );
        assert!(loaded.awaiting_step_id.is_none());
        assert!(loaded.approval_prompt.is_none());
        assert!(loaded.awaiting_since.is_none());
        assert!(loaded.expires_at.is_none());
        let reloaded = store.load(&run_id).unwrap();
        assert!(reloaded.awaiting.is_empty());
        assert!(reloaded.awaiting_step_id.is_none());
    }

    #[test]
    fn expire_if_overdue_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_a");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store.create(rec.clone(), "x").unwrap();

        let mut loaded = rec;
        assert!(store
            .expire_if_overdue(&mut loaded, now, None)
            .unwrap()
            .is_some());
        // Second call should be a no-op since status is no longer
        // AwaitingApproval.
        assert!(store
            .expire_if_overdue(&mut loaded, now, None)
            .unwrap()
            .is_none());
    }

    const SAMPLE_YAML: &str =
        "name: x\nsteps:\n  - id: a\n    agent: a\n    actions: []\n    prompt: hi\n";

    #[test]
    fn approve_flips_running_and_clears_pause_fields() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_appr_test");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.approval_prompt = Some("ok?".into());
        rec.awaiting_since = Some(Utc::now());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let decision = store.approve(&rec.id, "matt", Utc::now()).unwrap();
        assert!(matches!(decision, ApprovalDecision::Approved { .. }));
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
        assert!(reloaded.awaiting_step_id.is_none());
        assert!(reloaded.approval_prompt.is_none());
    }

    const GATE_YAML_ON_TIMEOUT_APPROVE: &str = "name: g\nsteps:\n  - id: deploy\n    approval:\n      timeout_seconds: 60\n      on_timeout: approve\n";
    const GATE_YAML_ON_TIMEOUT_REJECT: &str = "name: g\nsteps:\n  - id: deploy\n    approval:\n      timeout_seconds: 60\n      on_timeout: reject\n";

    #[test]
    fn approve_on_overdue_gate_with_on_timeout_approve_resumes_normally() {
        // The gate's own `on_timeout: approve` policy already resolved
        // the overdue wait — `store.approve()` must proceed exactly
        // like a normal operator approve rather than erroring.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_appr_timeout_approve");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store
            .create(rec.clone(), GATE_YAML_ON_TIMEOUT_APPROVE)
            .unwrap();

        let decision = store.approve(&rec.id, "matt", now).unwrap();
        assert!(matches!(
            decision,
            ApprovalDecision::Approved { ref step_id, .. } if step_id == "deploy"
        ));
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
    }

    #[test]
    fn approve_on_overdue_gate_with_on_timeout_reject_errors_expired_rejected() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_appr_timeout_reject");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store
            .create(rec.clone(), GATE_YAML_ON_TIMEOUT_REJECT)
            .unwrap();

        let err = store.approve(&rec.id, "matt", now).unwrap_err();
        match err {
            ApprovalError::ExpiredRejected { step_id, reason } => {
                assert_eq!(step_id, "deploy");
                assert!(reason.contains("approval expired"), "reason: {reason}");
            }
            other => panic!("expected ExpiredRejected, got {other:?}"),
        }
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
    }

    #[test]
    fn reject_on_overdue_gate_with_on_timeout_reject_returns_rejected_decision() {
        // The gate's own `on_timeout: reject` policy fired first —
        // `store.reject()` must report the identical `Rejected`
        // success shape it always does so the CLI's existing cleanup
        // wiring runs unconditionally.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_rej_timeout_reject");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store
            .create(rec.clone(), GATE_YAML_ON_TIMEOUT_REJECT)
            .unwrap();

        let decision = store
            .reject(&rec.id, "matt", "operator reason", now)
            .unwrap();
        match decision {
            ApprovalDecision::Rejected {
                step_id, reason, ..
            } => {
                assert_eq!(step_id, "deploy");
                // The auto-reject reason wins — the run was already
                // terminal by the time this explicit reject landed.
                assert!(reason.contains("approval expired"), "reason: {reason}");
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
    }

    #[test]
    fn approve_on_overdue_gate_with_no_matching_step_defaults_to_fail() {
        // awaiting_step_id doesn't match any step in the snapshot (or
        // the snapshot isn't a gate at all) → `gate_on_timeout`
        // collapses to `None` → today's unconditional Fail behavior.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_appr_no_gate_match");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.awaiting_since = Some(now - chrono::Duration::seconds(120));
        rec.expires_at = Some(now - chrono::Duration::seconds(30));
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store.approve(&rec.id, "matt", now).unwrap_err();
        assert!(matches!(err, ApprovalError::Expired(_)));
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Failed);
    }

    // ── Task 5b-1: the multi-gate awaiting-set (spec §7) ────────────────

    fn two_gate_record(id: &str) -> RunRecord {
        let mut rec = sample_record(id);
        rec.status = RunStatus::AwaitingApproval;
        let since = Utc::now();
        rec.awaiting = vec![
            AwaitingGate {
                step_id: "gate_a".into(),
                prompt: Some("approve a?".into()),
                since,
                expires_at: None,
            },
            AwaitingGate {
                step_id: "gate_b".into(),
                prompt: Some("approve b?".into()),
                since,
                expires_at: None,
            },
        ];
        rec.sync_awaiting_compat();
        rec
    }

    #[test]
    fn multi_gate_record_round_trips_through_disk_intact() {
        // A modern record with a real multi-gate `awaiting` set persists
        // and loads back byte-for-byte, and the derived-compat fields
        // mirror gate_a (the FIRST element) — not dropped, not stale.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = two_gate_record("run_multi_gate");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let loaded = store.load(&rec.id).unwrap();
        assert_eq!(loaded.awaiting, rec.awaiting);
        assert_eq!(loaded.awaiting.len(), 2);
        assert_eq!(loaded.awaiting_step_id.as_deref(), Some("gate_a"));
        assert_eq!(loaded.approval_prompt.as_deref(), Some("approve a?"));
        assert_eq!(loaded.awaiting_since, Some(rec.awaiting[0].since));
    }

    #[test]
    fn legacy_record_with_only_awaiting_step_id_normalizes_to_one_element_set() {
        // The on-disk shape of EVERY `run.json` written before this task
        // (and everything a single-gate code path still writes): empty
        // `awaiting`, only the legacy compat fields populated.
        // `awaiting_gates()` must synthesize a one-element set from them
        // WITHOUT mutating the record — the legacy shape re-persists
        // unchanged (the round-trip below never calls a mutator).
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_legacy_single_gate");
        assert!(
            rec.awaiting.is_empty(),
            "precondition: legacy fixture must not populate the new field"
        );
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let loaded = store.load(&rec.id).unwrap();
        // On-disk shape preserved exactly — reading never upgrades it.
        assert!(loaded.awaiting.is_empty());
        assert_eq!(loaded.awaiting_step_id.as_deref(), Some("deploy"));
        assert_eq!(loaded.approval_prompt.as_deref(), Some("ok?"));

        // The normalized view synthesizes a one-element set from the
        // legacy fields.
        let gates = loaded.awaiting_gates();
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0].step_id, "deploy");
        assert_eq!(gates[0].prompt.as_deref(), Some("ok?"));
        assert_eq!(gates[0].since, loaded.awaiting_since.unwrap());

        // Re-persisting the record UNCHANGED keeps the legacy shape byte-
        // for-byte (nothing here calls `sync_awaiting_compat` or mutates
        // `awaiting`) — proof `awaiting_gates()` is read-only.
        store.update(&loaded).unwrap();
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.awaiting.is_empty());
        assert_eq!(reloaded.awaiting_step_id.as_deref(), Some("deploy"));
    }

    #[test]
    fn record_json_with_no_awaiting_key_at_all_deserializes_and_normalizes() {
        // The REAL migration case: a `run.json` written before `awaiting`
        // existed has no such key in the file at all — not even `[]`.
        // `#[serde(default)]` must produce an empty `Vec` from a wholly
        // ABSENT key (the earlier round-trip tests only ever exercise a
        // record built from the `RunRecord` struct itself, which always
        // serializes SOME value for every field pre-5b-1-serde-attribute
        // or none at all now that `skip_serializing_if` is set — neither
        // proves the absent-key case a genuinely pre-existing on-disk
        // file has). Hand-written JSON, not constructed via the struct.
        let json = r#"{
            "id": "run_hand_written_legacy",
            "workflow_name": "investigate-then-fix",
            "status": "awaiting_approval",
            "inputs": {},
            "workspace_id": "ws_1",
            "workspace_path": "/tmp/proj",
            "transcript_dir": "/tmp/proj/.rupu/transcripts",
            "started_at": "2026-01-01T00:00:00Z",
            "awaiting_step_id": "deploy",
            "approval_prompt": "ok?",
            "awaiting_since": "2026-01-01T00:05:00Z"
        }"#;
        let rec: RunRecord =
            serde_json::from_str(json).expect("no `awaiting` key must still parse");
        assert!(
            rec.awaiting.is_empty(),
            "absent key must default to empty, not error or synthesize eagerly"
        );
        assert_eq!(rec.awaiting_step_id.as_deref(), Some("deploy"));

        let gates = rec.awaiting_gates();
        assert_eq!(gates.len(), 1, "normalizes to a one-element set on demand");
        assert_eq!(gates[0].step_id, "deploy");
        assert_eq!(gates[0].prompt.as_deref(), Some("ok?"));
    }

    #[test]
    fn record_json_with_no_permission_mode_key_deserializes_as_none() {
        // ISSUES.md I-24: `permission_mode` is new — every `run.json`
        // written before this task has no such key in the file at all.
        // `#[serde(default)]` must produce `None` from a wholly ABSENT
        // key, not error. Hand-written JSON (not built via `RunRecord`
        // itself), mirroring `record_json_with_no_awaiting_key_at_all_
        // deserializes_and_normalizes` above for the same reason: a
        // struct-built record always round-trips its own fields, which
        // doesn't prove the absent-key case a genuine pre-existing
        // on-disk file exercises.
        let json = r#"{
            "id": "run_hand_written_pre_i24",
            "workflow_name": "investigate-then-fix",
            "status": "completed",
            "inputs": {},
            "workspace_id": "ws_1",
            "workspace_path": "/tmp/proj",
            "transcript_dir": "/tmp/proj/.rupu/transcripts",
            "started_at": "2026-01-01T00:00:00Z"
        }"#;
        let rec: RunRecord =
            serde_json::from_str(json).expect("no `permission_mode` key must still parse");
        assert_eq!(
            rec.permission_mode, None,
            "absent key must default to None, not error"
        );
    }

    #[test]
    fn empty_awaiting_set_does_not_grow_an_awaiting_key_on_serialize() {
        // Mirrors how `next` is skipped on `Step` when empty — an empty
        // `awaiting` must not add a `"awaiting": []` key when a legacy or
        // terminal record re-persists, so a pre-5b-1 `run.json` (or a
        // just-expired/approved/rejected one, post the sync fix above)
        // stays byte-identical on rewrite instead of silently growing a
        // new key every future task would then have to tolerate too.
        let rec = sample_record("run_no_awaiting_key_on_write");
        assert!(rec.awaiting.is_empty());
        let json = serde_json::to_string(&rec).unwrap();
        assert!(
            !json.contains("\"awaiting\""),
            "empty `awaiting` must be omitted from the serialized record, got: {json}"
        );
    }

    #[test]
    fn approve_gate_by_id_shrinks_the_set_and_stays_awaiting_until_empty() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = two_gate_record("run_two_gate_approve");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        // Approve gate_a by id: it's removed, gate_b stays parked, the run
        // stays AwaitingApproval (NOT Running — the set is non-empty).
        let decision = store
            .approve_gate(&rec.id, "matt", Utc::now(), Some("gate_a"))
            .unwrap();
        assert!(matches!(
            decision,
            ApprovalDecision::Approved { ref step_id, .. } if step_id == "gate_a"
        ));
        let mid = store.load(&rec.id).unwrap();
        assert_eq!(mid.status, RunStatus::AwaitingApproval);
        assert_eq!(mid.awaiting.len(), 1);
        assert_eq!(mid.awaiting[0].step_id, "gate_b");
        // Derived-compat now mirrors the ONE remaining gate.
        assert_eq!(mid.awaiting_step_id.as_deref(), Some("gate_b"));

        // Approve gate_b by id: the set empties, the run flips to Running.
        let decision2 = store
            .approve_gate(&rec.id, "matt", Utc::now(), Some("gate_b"))
            .unwrap();
        assert!(matches!(
            decision2,
            ApprovalDecision::Approved { ref step_id, .. } if step_id == "gate_b"
        ));
        let done = store.load(&rec.id).unwrap();
        assert_eq!(done.status, RunStatus::Running);
        assert!(done.awaiting.is_empty());
        assert!(done.awaiting_step_id.is_none());
    }

    #[test]
    fn approve_with_no_gate_id_on_a_multi_gate_run_is_ambiguous() {
        // The legacy sole-gate `approve()` — and `approve_gate(None)` —
        // must refuse rather than silently approve whichever gate
        // happens to be first, once a run genuinely has more than one
        // parked gate.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = two_gate_record("run_two_gate_ambiguous");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store.approve(&rec.id, "matt", Utc::now()).unwrap_err();
        match err {
            ApprovalError::AmbiguousGate { run_id, candidates } => {
                assert_eq!(run_id, rec.id);
                assert_eq!(candidates, vec!["gate_a".to_string(), "gate_b".to_string()]);
            }
            other => panic!("expected AmbiguousGate, got {other:?}"),
        }
        // Nothing mutated — still AwaitingApproval with both gates intact.
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(reloaded.awaiting.len(), 2);
    }

    #[test]
    fn approve_gate_with_unknown_id_errors_gate_not_found() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = two_gate_record("run_two_gate_unknown_id");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store
            .approve_gate(&rec.id, "matt", Utc::now(), Some("no_such_gate"))
            .unwrap_err();
        assert!(matches!(err, ApprovalError::GateNotFound { .. }));
    }

    #[test]
    fn reject_gate_by_id_shrinks_the_set_before_flipping_to_rejected() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = two_gate_record("run_two_gate_reject");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store
            .reject_gate(&rec.id, "matt", "no", Utc::now(), Some("gate_a"))
            .unwrap();
        let mid = store.load(&rec.id).unwrap();
        assert_eq!(mid.status, RunStatus::AwaitingApproval);
        assert_eq!(mid.awaiting.len(), 1);
        assert_eq!(mid.awaiting[0].step_id, "gate_b");

        store
            .reject_gate(&rec.id, "matt", "no", Utc::now(), Some("gate_b"))
            .unwrap();
        let done = store.load(&rec.id).unwrap();
        assert_eq!(done.status, RunStatus::Rejected);
        assert!(done.awaiting.is_empty());
    }

    // ── Task 5b-2a: per-gate expiry (`expire_gate_if_overdue`) ──────────

    fn two_gate_record_with_expiry(
        id: &str,
        gate_a_expires_at: Option<DateTime<Utc>>,
        gate_b_expires_at: Option<DateTime<Utc>>,
    ) -> RunRecord {
        let mut rec = sample_record(id);
        rec.status = RunStatus::AwaitingApproval;
        let since = Utc::now() - chrono::Duration::seconds(120);
        rec.awaiting = vec![
            AwaitingGate {
                step_id: "gate_a".into(),
                prompt: Some("approve a?".into()),
                since,
                expires_at: gate_a_expires_at,
            },
            AwaitingGate {
                step_id: "gate_b".into(),
                prompt: Some("approve b?".into()),
                since,
                expires_at: gate_b_expires_at,
            },
        ];
        rec.sync_awaiting_compat();
        rec
    }

    #[test]
    fn expire_gate_if_overdue_reject_removes_only_the_overdue_gate_leaves_sibling_parked() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        // gate_a is overdue (timeout: reject); gate_b has NO timeout set —
        // it must never be touched by timing out gate_a.
        let rec = two_gate_record_with_expiry(
            "run_gate_a_overdue_reject",
            Some(now - chrono::Duration::seconds(30)),
            None,
        );
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_gate_if_overdue(&mut loaded, "gate_a", now, Some(TimeoutAction::Reject))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Reject));
        // Only gate_a is gone; the run stays AwaitingApproval because
        // gate_b is still parked (Reject terminates only if it EMPTIES
        // the set).
        assert_eq!(loaded.status, RunStatus::AwaitingApproval);
        assert_eq!(loaded.awaiting.len(), 1);
        assert_eq!(loaded.awaiting[0].step_id, "gate_b");
        assert_eq!(loaded.awaiting_step_id.as_deref(), Some("gate_b"));

        let reloaded = store.load(&loaded.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(reloaded.awaiting.len(), 1);
        assert_eq!(reloaded.awaiting[0].step_id, "gate_b");
    }

    /// The gate sweep lists runs, then expires each overdue gate. A
    /// decision landing in between — here gate_a's approval, recorded by a
    /// detached `workflow approve` — must survive gate_b's expiry: it is
    /// decided from the record as it is on disk, never from the caller's
    /// stale listing.
    #[test]
    fn expire_gate_if_overdue_never_writes_the_callers_stale_set() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = two_gate_record_with_expiry(
            "run_sweep_stale_listing",
            None,
            Some(now - chrono::Duration::seconds(30)),
        );
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut listed = store.load(&rec.id).unwrap();
        store
            .approve_gate(&rec.id, "child", now, Some("gate_a"))
            .unwrap();
        let outcome = store
            .expire_gate_if_overdue(&mut listed, "gate_b", now, Some(TimeoutAction::Reject))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Reject));

        let reloaded = store.load(&rec.id).unwrap();
        assert!(
            reloaded.awaiting.is_empty(),
            "gate_a must not be resurrected: {:?}",
            reloaded.awaiting
        );
        assert_eq!(
            reloaded.pending_decision("gate_a").map(|d| d.verdict),
            Some(GateVerdict::Approved),
            "gate_a's approval survives gate_b's expiry"
        );
        assert_eq!(
            listed.awaiting, reloaded.awaiting,
            "the caller's copy is refreshed"
        );
    }

    #[test]
    fn expire_gate_if_overdue_reject_flips_rejected_once_the_sole_gate_empties_the_set() {
        // Single-gate parity: a run with exactly ONE overdue gate must
        // reach the SAME terminal state `expire_if_overdue` reaches.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_sole_gate_overdue_reject");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting = vec![AwaitingGate {
            step_id: "deploy".into(),
            prompt: Some("ok?".into()),
            since: now - chrono::Duration::seconds(120),
            expires_at: Some(now - chrono::Duration::seconds(30)),
        }];
        rec.sync_awaiting_compat();
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_gate_if_overdue(&mut loaded, "deploy", now, Some(TimeoutAction::Reject))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Reject));
        assert_eq!(loaded.status, RunStatus::Rejected);
        assert!(loaded.awaiting.is_empty());
        assert!(loaded.awaiting_step_id.is_none());
        assert!(loaded.finished_at.is_some());

        match last_event(&store, "run_sole_gate_overdue_reject") {
            crate::executor::Event::RunCompleted { status, .. } => {
                assert_eq!(status, RunStatus::Rejected);
            }
            other => panic!("expected RunCompleted(rejected), got {other:?}"),
        }
    }

    #[test]
    fn expire_gate_if_overdue_fail_forces_whole_run_failed_even_with_sibling_parked() {
        // `on_timeout: fail` is an abort-the-run policy: timing out gate_a
        // fails the WHOLE run immediately, clearing gate_b too — unlike
        // Reject, Fail does not wait for the set to empty on its own.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = two_gate_record_with_expiry(
            "run_gate_a_overdue_fail",
            Some(now - chrono::Duration::seconds(30)),
            None,
        );
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_gate_if_overdue(&mut loaded, "gate_a", now, Some(TimeoutAction::Fail))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Fail));
        assert_eq!(loaded.status, RunStatus::Failed);
        assert!(
            loaded.awaiting.is_empty(),
            "Fail clears the WHOLE set, including sibling gate_b"
        );
        assert!(loaded.awaiting_step_id.is_none());

        let reloaded = store.load(&loaded.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Failed);
        assert!(reloaded.awaiting.is_empty());
    }

    #[test]
    fn expire_gate_if_overdue_approve_leaves_record_untouched_for_that_gate() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = two_gate_record_with_expiry(
            "run_gate_a_overdue_approve",
            Some(now - chrono::Duration::seconds(30)),
            None,
        );
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = rec.clone();
        let outcome = store
            .expire_gate_if_overdue(&mut loaded, "gate_a", now, Some(TimeoutAction::Approve))
            .unwrap();
        assert_eq!(outcome, Some(TimeoutAction::Approve));
        // Nothing mutated — both gates untouched, not persisted.
        assert_eq!(loaded.awaiting, rec.awaiting);
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.awaiting.len(), 2);
    }

    #[test]
    fn expire_gate_if_overdue_is_noop_for_a_gate_not_currently_parked() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = two_gate_record_with_expiry(
            "run_gate_unknown_id",
            Some(now - chrono::Duration::seconds(30)),
            None,
        );
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_gate_if_overdue(
                &mut loaded,
                "no_such_gate",
                now,
                Some(TimeoutAction::Reject),
            )
            .unwrap();
        assert!(outcome.is_none());
        assert_eq!(
            loaded.awaiting.len(),
            2,
            "unrelated gate id must not touch the set"
        );
    }

    #[test]
    fn expire_gate_if_overdue_is_noop_when_gate_has_no_timeout() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        // gate_b has no timeout_seconds — never expires no matter `now`.
        let rec = two_gate_record_with_expiry("run_gate_b_no_timeout", None, None);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = rec;
        let outcome = store
            .expire_gate_if_overdue(&mut loaded, "gate_b", now, Some(TimeoutAction::Reject))
            .unwrap();
        assert!(outcome.is_none());
        assert_eq!(loaded.awaiting.len(), 2);
    }

    #[test]
    fn single_gate_approve_via_legacy_entrypoint_is_unaffected_by_the_set_model() {
        // Primary safety invariant: a one-gate run behaves EXACTLY as
        // before this task through the unchanged `approve()` signature —
        // `awaiting.len() == 1`, `awaiting_step_id` set, `approve(None)`
        // (i.e. plain `approve()`) resolves the sole gate with no
        // ambiguity error.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_single_gate_parity");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        assert_eq!(rec.awaiting_gates().len(), 1);

        let decision = store.approve(&rec.id, "matt", Utc::now()).unwrap();
        assert!(matches!(
            decision,
            ApprovalDecision::Approved { ref step_id, .. } if step_id == "deploy"
        ));
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
        assert!(reloaded.awaiting.is_empty());
        assert!(reloaded.awaiting_step_id.is_none());
        assert!(reloaded.approval_prompt.is_none());
        assert!(reloaded.awaiting_since.is_none());
    }

    #[test]
    fn step_kind_round_trips_through_jsonl() {
        // Each variant must round-trip cleanly through serde so the
        // line-stream printer can dispatch on the persisted value.
        for kind in [
            StepKind::Linear,
            StepKind::ForEach,
            StepKind::Parallel,
            StepKind::Panel,
            StepKind::Branch,
            StepKind::Split,
            StepKind::Join,
            StepKind::Loop,
            StepKind::Action,
            StepKind::ApprovalGate,
        ] {
            let mut rec = sample_step_result("k");
            rec.kind = kind;
            let json = serde_json::to_string(&rec).unwrap();
            let parsed: StepResultRecord = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.kind, kind);
        }
    }

    /// Task 5b-2b-ii: `Split`'s wire repr is exactly `"split"` (the same
    /// `snake_case` convention every other variant uses), and it round-trips
    /// through the same JSONL shape a live split-node `StepResult` is
    /// persisted as.
    #[test]
    fn step_kind_split_serializes_to_snake_case_split() {
        assert_eq!(
            serde_json::to_string(&StepKind::Split).unwrap(),
            "\"split\""
        );
        let parsed: StepKind = serde_json::from_str("\"split\"").unwrap();
        assert_eq!(parsed, StepKind::Split);
    }

    /// Join's wire repr is exactly `"join"` (the same `snake_case`
    /// convention every other variant uses), and it round-trips through
    /// the same JSONL shape a live join-node `StepResult` is persisted as.
    /// Mirrors [`step_kind_split_serializes_to_snake_case_split`].
    #[test]
    fn step_kind_join_serializes_to_snake_case_join() {
        assert_eq!(serde_json::to_string(&StepKind::Join).unwrap(), "\"join\"");
        let parsed: StepKind = serde_json::from_str("\"join\"").unwrap();
        assert_eq!(parsed, StepKind::Join);
    }

    /// Phase 3: `Loop`'s wire repr is exactly `"loop"` (the same
    /// `snake_case` convention every other variant uses), and it round-trips
    /// through the same JSONL shape a live loop-super-node `StepResult` is
    /// persisted as. Mirrors [`step_kind_split_serializes_to_snake_case_split`].
    #[test]
    fn step_kind_loop_serializes_to_snake_case_loop() {
        assert_eq!(serde_json::to_string(&StepKind::Loop).unwrap(), "\"loop\"");
        let parsed: StepKind = serde_json::from_str("\"loop\"").unwrap();
        assert_eq!(parsed, StepKind::Loop);
    }

    /// Phase 3, PRIMARY SAFETY INVARIANT: a legacy on-disk record with
    /// `kind: "split"` — either a real split node, or (pre-this-task) a
    /// loop super-node that was persisted under the reused `Split` variant
    /// — still deserializes cleanly as `StepKind::Split`. Adding `Loop` is
    /// additive; it must never break reading an old record.
    #[test]
    fn legacy_split_kind_record_still_deserializes_as_split() {
        let json = serde_json::json!({
            "step_id": "old_loop_or_split",
            "run_id": "run_old",
            "transcript_path": "",
            "output": "",
            "success": true,
            "skipped": false,
            "rendered_prompt": "",
            "kind": "split",
            "finished_at": Utc::now().to_rfc3339(),
        });
        let parsed: StepResultRecord = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.kind, StepKind::Split);
    }

    #[test]
    fn step_result_record_without_kind_field_defaults_to_linear() {
        // Back-compat: pre-PR-B step_results.jsonl files have records
        // without `kind`. They must deserialize as Linear so older
        // runs still render correctly when the user re-attaches.
        let json = serde_json::json!({
            "step_id": "ancient",
            "run_id": "run_old",
            "transcript_path": "/tmp/old.jsonl",
            "output": "x",
            "success": true,
            "skipped": false,
            "rendered_prompt": "p",
            "finished_at": Utc::now().to_rfc3339(),
        });
        let parsed: StepResultRecord = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.kind, StepKind::Linear);
    }

    /// Task 5b-2b-ii, PRIMARY SAFETY INVARIANT: a legacy on-disk record with
    /// `kind: "branch"` — either a real branch, or (pre-this-task) a split
    /// node that was persisted under the reused `Branch` variant — still
    /// deserializes cleanly as `StepKind::Branch`. Adding `Split` is
    /// additive; it must never break reading an old record.
    #[test]
    fn legacy_branch_kind_record_still_deserializes_as_branch() {
        let json = serde_json::json!({
            "step_id": "old_split_or_branch",
            "run_id": "run_old",
            "transcript_path": "",
            "output": "",
            "success": true,
            "skipped": false,
            "rendered_prompt": "",
            "kind": "branch",
            "finished_at": Utc::now().to_rfc3339(),
        });
        let parsed: StepResultRecord = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.kind, StepKind::Branch);
    }

    #[test]
    fn reject_flips_to_rejected_and_records_reason() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_rej_test");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let decision = store
            .reject(&rec.id, "matt", "looks risky", Utc::now())
            .unwrap();
        assert!(matches!(decision, ApprovalDecision::Rejected { .. }));
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
        assert!(reloaded.error_message.unwrap().contains("looks risky"));
    }

    fn awaiting_record(id: &str) -> RunRecord {
        let mut rec = sample_record(id);
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting_step_id = Some("deploy".into());
        rec.approval_prompt = Some("ok?".into());
        rec.awaiting_since = Some(Utc::now());
        rec
    }

    #[test]
    fn request_resume_approval_records_the_approval_and_asks_for_a_runner() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_resume_appr");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let now = Utc::now();
        let decision = store
            .request_resume_approval(&rec.id, "matt", None, now, None)
            .unwrap();
        assert_eq!(
            decision,
            ApprovalDecision::Approved {
                run_id: rec.id.clone(),
                step_id: "deploy".into(),
                approver: Some("matt".into()),
            }
        );

        let reloaded = store.load(&rec.id).unwrap();
        // The approval is recorded now (spec §7 — a second web approval of
        // another gate can't overwrite it), and the marker asks the resume
        // worker for the runner that applies it. Its only gate decided, the
        // run is no longer parked.
        assert_eq!(reloaded.status, RunStatus::Running);
        assert!(reloaded.awaiting.is_empty());
        assert_eq!(reloaded.awaiting_step_id, None);
        assert_eq!(reloaded.gate_decisions.len(), 1);
        let d = &reloaded.gate_decisions[0];
        assert_eq!(
            (d.step_id.as_str(), d.verdict, d.via.as_str()),
            ("deploy", GateVerdict::Approved, "human")
        );
        assert_eq!(d.approver.as_deref(), Some("matt"));
        assert_eq!(reloaded.resume_requested_at, Some(now));
        // `gate_id: None` — the marker names no gate.
        assert_eq!(reloaded.resume_gate_id, None);
    }

    /// A 2-gate `AwaitingApproval` record — both `gate_a` and `gate_b`
    /// genuinely parked (not the legacy compat-only shape).
    fn multi_gate_awaiting_record(id: &str) -> RunRecord {
        let mut rec = sample_record(id);
        rec.status = RunStatus::AwaitingApproval;
        let since = Utc::now();
        rec.awaiting = vec![
            AwaitingGate {
                step_id: "gate_a".into(),
                prompt: Some("approve a?".into()),
                since,
                expires_at: None,
            },
            AwaitingGate {
                step_id: "gate_b".into(),
                prompt: Some("approve b?".into()),
                since,
                expires_at: None,
            },
        ];
        rec.sync_awaiting_compat();
        rec
    }

    #[test]
    fn request_resume_approval_with_gate_targets_that_gate_on_a_multi_gate_run() {
        // Spec §7: the targeted gate's approval is recorded on the run —
        // durable and per gate, so a concurrent approval of the sibling is
        // kept too — and only that gate leaves the parked set.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = multi_gate_awaiting_record("run_resume_multi_b");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let now = Utc::now();
        let decision = store
            .request_resume_approval(&rec.id, "web", None, now, Some("gate_b"))
            .unwrap();
        assert_eq!(
            decision,
            ApprovalDecision::Approved {
                run_id: rec.id.clone(),
                step_id: "gate_b".into(),
                approver: Some("web".into()),
            }
        );

        let reloaded = store.load(&rec.id).unwrap();
        // gate_a stays parked and approvable; gate_b's approval waits for
        // its runner.
        assert_eq!(reloaded.status, RunStatus::AwaitingApproval);
        assert_eq!(reloaded.awaiting.len(), 1);
        assert_eq!(reloaded.awaiting[0].step_id, "gate_a");
        assert_eq!(reloaded.awaiting_step_id.as_deref(), Some("gate_a"));
        assert_eq!(reloaded.gate_decisions.len(), 1);
        assert_eq!(reloaded.gate_decisions[0].step_id, "gate_b");
        assert_eq!(reloaded.gate_decisions[0].approver.as_deref(), Some("web"));
        assert_eq!(reloaded.resume_requested_at, Some(now));
        assert_eq!(reloaded.resume_gate_id.as_deref(), Some("gate_b"));
    }

    #[test]
    fn request_resume_approval_with_no_gate_on_a_multi_gate_run_is_ambiguous() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = multi_gate_awaiting_record("run_resume_multi_ambig");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store
            .request_resume_approval(&rec.id, "web", None, Utc::now(), None)
            .unwrap_err();
        match err {
            ApprovalError::AmbiguousGate { run_id, candidates } => {
                assert_eq!(run_id, rec.id);
                assert_eq!(candidates, vec!["gate_a".to_string(), "gate_b".to_string()]);
            }
            other => panic!("expected AmbiguousGate, got {other:?}"),
        }
        // No marker was set — the run is untouched by the failed attempt.
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_requested_at.is_none());
        assert_eq!(reloaded.awaiting.len(), 2);
    }

    #[test]
    fn request_resume_approval_with_unknown_gate_id_on_multi_gate_run_errors() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = multi_gate_awaiting_record("run_resume_multi_unknown");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store
            .request_resume_approval(&rec.id, "web", None, Utc::now(), Some("nope"))
            .unwrap_err();
        assert!(matches!(err, ApprovalError::GateNotFound { .. }));
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_requested_at.is_none());
    }

    #[test]
    fn request_resume_approval_with_gate_id_matching_sole_gate_is_unchanged() {
        // Sole-gate parity: an explicit `gate_id` that happens to name the
        // one parked gate on a 1-gate run resolves identically to `None`
        // (`approve_gate(Some(sole)) == approve_gate(None)`); the marker
        // records the gate the caller named — contrast with
        // `request_resume_approval_records_the_approval_and_asks_for_a_runner`,
        // which names none and leaves `resume_gate_id` `None`.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_resume_sole_gate_named");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let now = Utc::now();
        let decision = store
            .request_resume_approval(&rec.id, "web", None, now, Some("deploy"))
            .unwrap();
        assert_eq!(
            decision,
            ApprovalDecision::Approved {
                run_id: rec.id.clone(),
                step_id: "deploy".into(),
                approver: Some("web".into()),
            }
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
        assert_eq!(reloaded.awaiting_step_id, None);
        assert_eq!(reloaded.gate_decisions.len(), 1);
        assert_eq!(reloaded.gate_decisions[0].step_id, "deploy");
        assert_eq!(reloaded.resume_requested_at, Some(now));
        assert_eq!(reloaded.resume_gate_id.as_deref(), Some("deploy"));
    }

    #[test]
    fn request_resume_approval_with_wrong_gate_id_on_sole_gate_run_errors() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_resume_sole_gate_wrong");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store
            .request_resume_approval(&rec.id, "web", None, Utc::now(), Some("not-deploy"))
            .unwrap_err();
        assert!(matches!(err, ApprovalError::GateNotFound { .. }));
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_requested_at.is_none());
    }

    #[test]
    fn request_resume_approval_on_non_awaiting_run_errors() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_resume_running");
        rec.status = RunStatus::Running;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store
            .request_resume_approval(&rec.id, "matt", None, Utc::now(), None)
            .unwrap_err();
        assert!(matches!(err, ApprovalError::NotAwaiting(_)));
    }

    #[test]
    fn request_resume_approval_accepts_paused_status() {
        // T4: the manual-pause resume path (`POST /api/runs/:id/resume`,
        // `LocalHostConnector::resume_run`) reuses this same marker-only
        // method for a `Paused` run, not just `AwaitingApproval`.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_resume_paused");
        rec.status = RunStatus::Paused;
        rec.awaiting_step_id = Some("build".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let now = Utc::now();
        let decision = store
            .request_resume_approval(&rec.id, "web", None, now, None)
            .unwrap();
        assert_eq!(
            decision,
            ApprovalDecision::Approved {
                run_id: rec.id.clone(),
                step_id: "build".into(),
                approver: Some("web".into()),
            }
        );

        let reloaded = store.load(&rec.id).unwrap();
        // Marker-only: status stays Paused; only the resume marker is added.
        assert_eq!(reloaded.status, RunStatus::Paused);
        assert_eq!(reloaded.resume_requested_at, Some(now));
    }

    #[test]
    fn request_resume_approval_accepts_paused_status_without_awaiting_step_id() {
        // An externally-triggered pause (`RunStore::pause`) may not know a
        // specific step id. Unlike the `AwaitingApproval` case (which hard-
        // errors on a missing `awaiting_step_id` — that would mean a
        // corrupt record), a `Paused` run with none falls back to an empty
        // step id rather than erroring — the resume path doesn't need it.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_resume_paused_nostep");
        rec.status = RunStatus::Paused;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let decision = store
            .request_resume_approval(&rec.id, "web", None, Utc::now(), None)
            .unwrap();
        assert_eq!(
            decision,
            ApprovalDecision::Approved {
                run_id: rec.id.clone(),
                step_id: String::new(),
                approver: Some("web".into()),
            }
        );
    }

    #[test]
    fn pause_marks_running_as_paused() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_pause_running");
        rec.status = RunStatus::Running;
        rec.active_step_id = Some("build".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store.pause(&rec.id, Utc::now()).unwrap();

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Paused);
        // Best-effort observability: the active step is copied over.
        assert_eq!(reloaded.awaiting_step_id.as_deref(), Some("build"));
    }

    #[test]
    fn pause_rejects_terminal_run() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_pause_done");
        rec.status = RunStatus::Completed;
        rec.finished_at = Some(Utc::now());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store.pause(&rec.id, Utc::now()).unwrap_err();
        assert!(matches!(
            err,
            PauseError::AlreadyTerminal(RunStatus::Completed)
        ));
    }

    #[test]
    fn pause_rejects_already_paused_or_awaiting() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());

        let mut paused = sample_record("run_pause_twice");
        paused.status = RunStatus::Paused;
        store.create(paused.clone(), SAMPLE_YAML).unwrap();
        assert!(matches!(
            store.pause(&paused.id, Utc::now()).unwrap_err(),
            PauseError::NotRunning(RunStatus::Paused)
        ));

        let mut awaiting = sample_record("run_pause_awaiting");
        awaiting.status = RunStatus::AwaitingApproval;
        store.create(awaiting.clone(), SAMPLE_YAML).unwrap();
        assert!(matches!(
            store.pause(&awaiting.id, Utc::now()).unwrap_err(),
            PauseError::NotRunning(RunStatus::AwaitingApproval)
        ));
    }

    #[test]
    fn paused_seed_round_trips_through_disk() {
        // The crux of T4: a mid-step manual pause's seed transcript must
        // survive a process restart (the CP-driven resume worker spawns a
        // FRESH `rupu workflow resume` subprocess) so the resume can
        // reconstruct `ResumeState::paused_steps` from disk, not memory.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_seed");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        // No sidecar written yet — reads back empty, not an error.
        assert!(store.read_paused_seed(&rec.id).unwrap().is_empty());

        let seed = vec![
            Message::user("do the thing"),
            Message::assistant("working on it"),
            Message::tool_result("toolu_1", "partial output", false),
        ];
        store.write_paused_seed(&rec.id, &seed).unwrap();

        let reloaded = store.read_paused_seed(&rec.id).unwrap();
        assert_eq!(reloaded.len(), seed.len());
        assert_eq!(reloaded[0].role, seed[0].role);

        store.clear_paused_seed(&rec.id).unwrap();
        assert!(store.read_paused_seed(&rec.id).unwrap().is_empty());
        // Clearing an already-cleared (or never-written) seed is a no-op,
        // not an error.
        store.clear_paused_seed(&rec.id).unwrap();
    }

    #[test]
    fn paused_seeds_round_trip_and_fall_back_to_the_legacy_single_seed() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_seeds");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        assert!(store
            .read_paused_seeds(&rec.id, Some("a"))
            .unwrap()
            .is_empty());

        // A run paused by a binary that only wrote the legacy single seed:
        // attributed to the record's `awaiting_step_id`.
        let legacy = vec![Message::user("legacy")];
        store.write_paused_seed(&rec.id, &legacy).unwrap();
        let read = store.read_paused_seeds(&rec.id, Some("a")).unwrap();
        let ids = |read: &[crate::runner::PausedStep]| {
            read.iter().map(|p| p.step_id.clone()).collect::<Vec<_>>()
        };
        assert_eq!(ids(&read), vec!["a"]);
        assert!(store.read_paused_seeds(&rec.id, None).unwrap().is_empty());

        // The multi-step map wins over the legacy file once present, and
        // keeps each step's loaded skills.
        let notes = rupu_agent::LoadedSkill {
            name: "notes".into(),
            content_hash: "abc".into(),
        };
        let step = |id: &str, messages: Vec<Message>, loaded: Vec<rupu_agent::LoadedSkill>| {
            crate::runner::PausedStep {
                step_id: id.into(),
                seed_messages: messages,
                loaded_skills: loaded,
            }
        };
        store
            .write_paused_seeds(
                &rec.id,
                &[
                    step("a", vec![Message::user("a")], Vec::new()),
                    step(
                        "b",
                        vec![Message::user("b"), Message::assistant("b1")],
                        vec![notes.clone()],
                    ),
                ],
            )
            .unwrap();
        let read = store.read_paused_seeds(&rec.id, Some("a")).unwrap();
        assert_eq!(ids(&read), vec!["a", "b"]);
        assert_eq!(read[1].seed_messages.len(), 2);
        assert_eq!(read[1].loaded_skills, vec![notes]);

        // A map written before loaded skills were kept: bare messages.
        let bare = BTreeMap::from([("c".to_string(), vec![Message::user("c")])]);
        std::fs::write(
            store.paused_seeds_path(&rec.id),
            serde_json::to_vec(&bare).unwrap(),
        )
        .unwrap();
        let read = store.read_paused_seeds(&rec.id, None).unwrap();
        assert_eq!(ids(&read), vec!["c"]);
        assert_eq!(read[0].seed_messages.len(), 1);
        assert!(read[0].loaded_skills.is_empty());

        // Clearing removes BOTH sidecars.
        store.clear_paused_seed(&rec.id).unwrap();
        assert!(store
            .read_paused_seeds(&rec.id, Some("a"))
            .unwrap()
            .is_empty());
        assert!(store.read_paused_seed(&rec.id).unwrap().is_empty());
    }

    #[test]
    fn pause_marker_round_trips_through_disk() {
        // The delivery channel for a *detached* run process (T4): `cp
        // serve`'s `pause_run` writes the marker, and the CLI's poller
        // (`spawn_pause_marker_poller`) watches `pause_marker_exists` to
        // trip its own cancellation token. Exercise the write/exists/clear
        // cycle directly against disk.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = sample_record("run_pause_marker");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        assert!(!store.pause_marker_exists(&rec.id));
        assert!(!store.pause_marker_path(&rec.id).exists());

        store.set_pause_marker(&rec.id).unwrap();
        assert!(store.pause_marker_exists(&rec.id));
        assert!(store.pause_marker_path(&rec.id).is_file());

        store.clear_pause_marker(&rec.id).unwrap();
        assert!(!store.pause_marker_exists(&rec.id));

        // Clearing an already-cleared (or never-written) marker is a
        // no-op, not an error — the poller and the resume path both call
        // this defensively without checking existence first.
        store.clear_pause_marker(&rec.id).unwrap();
        assert!(!store.pause_marker_exists(&rec.id));
    }

    #[test]
    fn list_pending_resume_filters_on_marker_and_lease() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();

        // No marker, awaiting → never listed (marker absent).
        let mut plain = sample_record("run_plain");
        plain.status = RunStatus::AwaitingApproval;
        store.create(plain, SAMPLE_YAML).unwrap();

        // Awaiting + marked, never claimed → listed.
        let mut marked = sample_record("run_marked");
        marked.status = RunStatus::AwaitingApproval;
        marked.resume_requested_at = Some(now);
        store.create(marked, SAMPLE_YAML).unwrap();

        // Awaiting + marked + freshly claimed (within TTL) → excluded.
        let mut fresh = sample_record("run_fresh_claim");
        fresh.status = RunStatus::AwaitingApproval;
        fresh.resume_requested_at = Some(now);
        fresh.resume_claimed_at = Some(now);
        fresh.resume_claimed_by = Some("w1".into());
        store.create(fresh, SAMPLE_YAML).unwrap();

        // Marked but already Rejected (reject-after-approve race): the
        // stale marker must NOT cause it to be picked up for resume.
        let mut rejected = sample_record("run_rejected_marker");
        rejected.status = RunStatus::Rejected;
        rejected.resume_requested_at = Some(now);
        store.create(rejected, SAMPLE_YAML).unwrap();

        let pending = store.list_pending_resume(now).unwrap();
        let ids: Vec<&str> = pending.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["run_marked"]);

        // Advance well past the lease → the stale claim is re-included,
        // but the Rejected run is still excluded (status gates it out).
        let later = now + RunStore::RESUME_LEASE + chrono::Duration::seconds(1);
        let pending_later = store.list_pending_resume(later).unwrap();
        let mut ids_later: Vec<&str> = pending_later.iter().map(|r| r.id.as_str()).collect();
        ids_later.sort();
        assert_eq!(ids_later, vec!["run_fresh_claim", "run_marked"]);
    }

    #[test]
    fn list_pending_resume_also_includes_marked_paused_runs() {
        // T4: a manual-pause resume request (`POST /api/runs/:id/resume`)
        // marks a `Paused` run the exact same way an approval resume marks
        // an `AwaitingApproval` one — the worker's `list_pending_resume`
        // poll must surface both so it can dispatch the right subcommand.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();

        let mut paused = sample_record("run_paused_marked");
        paused.status = RunStatus::Paused;
        paused.resume_requested_at = Some(now);
        store.create(paused, SAMPLE_YAML).unwrap();

        // A Paused run with NO marker is still excluded (marker-gated).
        let mut paused_unmarked = sample_record("run_paused_unmarked");
        paused_unmarked.status = RunStatus::Paused;
        store.create(paused_unmarked, SAMPLE_YAML).unwrap();

        let pending = store.list_pending_resume(now).unwrap();
        let ids: Vec<&str> = pending.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["run_paused_marked"]);
    }

    #[test]
    fn claim_resume_respects_live_lease_then_reclaims_after_ttl() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_claim");
        rec.resume_requested_at = Some(now);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        // First claim succeeds.
        assert!(store.claim_resume(&rec.id, "w1", now).unwrap());
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.resume_claimed_by.as_deref(), Some("w1"));

        // Second claim within the lease window is refused.
        let within = now + chrono::Duration::seconds(10);
        assert!(!store.claim_resume(&rec.id, "w2", within).unwrap());

        // After the lease elapses, the run is reclaimable.
        let after = now + RunStore::RESUME_LEASE + chrono::Duration::seconds(1);
        assert!(store.claim_resume(&rec.id, "w2", after).unwrap());
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.resume_claimed_by.as_deref(), Some("w2"));
    }

    #[test]
    fn clear_resume_drops_marker_and_claim() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_clear");
        rec.resume_requested_at = Some(now);
        rec.resume_claimed_at = Some(now);
        rec.resume_claimed_by = Some("w1".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store.clear_resume(&rec.id, now).unwrap();
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_requested_at.is_none());
        assert!(reloaded.resume_claimed_at.is_none());
        assert!(reloaded.resume_claimed_by.is_none());
    }

    #[test]
    fn clear_resume_nulls_resume_mode() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_clear_mode");
        rec.resume_requested_at = Some(now);
        rec.resume_claimed_at = Some(now);
        rec.resume_claimed_by = Some("w1".into());
        rec.resume_mode = Some("bypass".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store.clear_resume(&rec.id, now).unwrap();
        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_mode.is_none());
        assert!(reloaded.resume_requested_at.is_none());
        assert!(reloaded.resume_claimed_at.is_none());
        assert!(reloaded.resume_claimed_by.is_none());
    }

    #[test]
    fn request_resume_approval_records_valid_mode() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_resume_mode");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store
            .request_resume_approval(&rec.id, "matt", Some("bypass"), Utc::now(), None)
            .unwrap();

        let reloaded = store.load(&rec.id).unwrap();
        // Marker set, mode stored for the runner it asks for.
        assert_eq!(reloaded.resume_mode.as_deref(), Some("bypass"));
        assert!(reloaded.resume_requested_at.is_some());
        assert_eq!(reloaded.gate_decisions.len(), 1);
    }

    #[test]
    fn request_resume_approval_drops_invalid_mode() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_resume_bad_mode");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store
            .request_resume_approval(&rec.id, "matt", Some("turbo"), Utc::now(), None)
            .unwrap();

        let reloaded = store.load(&rec.id).unwrap();
        assert!(reloaded.resume_mode.is_none());
        assert!(reloaded.resume_requested_at.is_some());
    }

    #[test]
    fn cancel_running_marks_cancelled_and_clears_fields() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_cancel_running");
        rec.status = RunStatus::Running;
        // No live pid: non-live path → was_running false, status Cancelled.
        rec.runner_pid = None;
        rec.active_step_id = Some("step_a".into());
        rec.active_step_agent = Some("agent_a".into());
        rec.awaiting_step_id = Some("deploy".into());
        rec.approval_prompt = Some("ok?".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let outcome = store.cancel(&rec.id, "matt", "stop it", now).unwrap();
        assert_eq!(
            outcome,
            CancelOutcome::MarkedCancelled {
                pid: None,
                was_running: false,
            }
        );

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert!(reloaded.status.is_terminal());
        assert_eq!(reloaded.finished_at, Some(now));
        assert_eq!(reloaded.error_message.as_deref(), Some("stop it"));
        assert!(reloaded.runner_pid.is_none());
        assert!(reloaded.active_step_id.is_none());
        assert!(reloaded.active_step_agent.is_none());
        assert!(reloaded.awaiting_step_id.is_none());
        assert!(reloaded.approval_prompt.is_none());
    }

    /// The runner's terminal flip must not overwrite a cancel that landed
    /// on disk (from another process) while the run was finishing.
    #[test]
    fn a_terminal_update_preserves_an_on_disk_cancel() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_cancel_vs_done");
        rec.status = RunStatus::Running;
        rec.runner_pid = None;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        store
            .cancel(&rec.id, "matt", "stop it", Utc::now())
            .unwrap();

        // The runner's stale in-memory record, about to be flipped.
        let mut done = rec.clone();
        done.status = RunStatus::Completed;
        done.finished_at = Some(Utc::now());
        assert!(
            !store.update_unless_cancelled(&done).unwrap(),
            "the cancel is preserved, nothing written"
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert_eq!(reloaded.error_message.as_deref(), Some("stop it"));

        // Not cancelled: the write goes through as before.
        let mut plain = sample_record("run_done_plain");
        plain.status = RunStatus::Running;
        store.create(plain.clone(), SAMPLE_YAML).unwrap();
        plain.status = RunStatus::Completed;
        assert!(store.update_unless_cancelled(&plain).unwrap());
        assert_eq!(store.load(&plain.id).unwrap().status, RunStatus::Completed);
    }

    /// The mid-run writers (active step, loop progress, a resumed run's
    /// pid) load → modify → write under the run lock, and a `Cancelled`
    /// that landed on disk is preserved: the closure never runs and
    /// nothing is written — a cancel is not reset to `Running`.
    #[test]
    fn a_mid_run_modify_preserves_an_on_disk_cancel() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_modify_vs_cancel");
        rec.status = RunStatus::Running;
        rec.runner_pid = None;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        // Running: the modification lands, and the written record comes back.
        let written = store
            .modify_unless_cancelled(&rec.id, |r| {
                r.active_step_id = Some("step-a".into());
                true
            })
            .unwrap()
            .expect("not cancelled");
        assert_eq!(written.active_step_id.as_deref(), Some("step-a"));
        assert_eq!(
            store.load(&rec.id).unwrap().active_step_id.as_deref(),
            Some("step-a")
        );

        // The closure can decline the write (nothing changed on disk).
        let unchanged = store
            .modify_unless_cancelled(&rec.id, |r| {
                r.active_step_id = None;
                false
            })
            .unwrap()
            .expect("not cancelled");
        assert_eq!(unchanged.active_step_id, None, "the closure's view");
        assert_eq!(
            store.load(&rec.id).unwrap().active_step_id.as_deref(),
            Some("step-a"),
            "declined: not written"
        );

        // Cancelled on disk since the writer's last look: preserved.
        store
            .cancel(&rec.id, "matt", "stop it", Utc::now())
            .unwrap();
        let ran = std::cell::Cell::new(false);
        let preserved = store
            .modify_unless_cancelled(&rec.id, |r| {
                ran.set(true);
                r.status = RunStatus::Running;
                true
            })
            .unwrap();
        assert!(preserved.is_none(), "the cancel wins");
        assert!(!ran.get(), "the closure never ran");
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert_eq!(reloaded.error_message.as_deref(), Some("stop it"));
        assert_eq!(reloaded.active_step_id, None, "the cancel cleared it");

        // A missing run is an error, not a silent no-op.
        assert!(matches!(
            store.modify_unless_cancelled("run_missing", |_| true),
            Err(RunStoreError::NotFound(_))
        ));
    }

    /// The flip and a concurrent cancel serialize on `run.json.lock`: a
    /// cancel holding the lock lands first, and the flip — which waited for
    /// it — then sees it and preserves it.
    #[test]
    fn a_terminal_update_waits_for_a_cancel_holding_the_run_lock() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_cancel_lock_wait");
        rec.status = RunStatus::Running;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let lock_path = store.run_dir(&rec.id).join("run.json.lock");
        let other_store = RunStore::new(tmp.path().to_path_buf());
        let mut cancelled = rec.clone();
        cancelled.status = RunStatus::Cancelled;
        cancelled.error_message = Some("stop it".into());
        // Another process: holds the lock, writes its cancel 300ms later,
        // then releases.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .unwrap();
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            other_store.update(&cancelled).unwrap();
            drop(file);
        });
        locked_rx.recv().unwrap();
        let mut done = rec.clone();
        done.status = RunStatus::Completed;
        let started = std::time::Instant::now();
        let written = store.update_unless_cancelled(&done).unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "waited for the holder ({:?})",
            started.elapsed()
        );
        holder.join().unwrap();
        assert!(!written, "the cancel that landed under the lock wins");
        assert_eq!(store.load(&rec.id).unwrap().status, RunStatus::Cancelled);
    }

    /// The wait for the run lock is bounded: a wedged holder delays the flip
    /// by [`RUN_JSON_LOCK_WAIT`], after which it proceeds unlocked.
    #[test]
    fn a_wedged_run_lock_holder_does_not_block_the_flip_forever() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_cancel_lock_wedged");
        rec.status = RunStatus::Running;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(store.run_dir(&rec.id).join("run.json.lock"))
            .unwrap();
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let mut done = rec.clone();
        done.status = RunStatus::Completed;
        let started = std::time::Instant::now();
        assert!(store.update_unless_cancelled(&done).unwrap());
        let waited = started.elapsed();
        assert!(
            waited >= RUN_JSON_LOCK_WAIT && waited < RUN_JSON_LOCK_WAIT * 3,
            "bounded by the lock wait: {waited:?}"
        );
        assert_eq!(store.load(&rec.id).unwrap().status, RunStatus::Completed);
    }

    /// `pause` and a concurrent cancel serialize on `run.json.lock`: a
    /// cancel holding the lock lands first, and the pause — which waited
    /// for it — then finds the run terminal, refuses, and writes nothing.
    #[test]
    fn a_pause_waits_for_a_cancel_holding_the_run_lock_and_never_overwrites_it() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_pause_vs_cancel");
        rec.status = RunStatus::Running;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let lock_path = store.run_dir(&rec.id).join("run.json.lock");
        let other_store = RunStore::new(tmp.path().to_path_buf());
        let mut cancelled = rec.clone();
        cancelled.status = RunStatus::Cancelled;
        cancelled.error_message = Some("stop it".into());
        // Another process: holds the lock, writes its cancel 300ms later,
        // then releases.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .unwrap();
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            other_store.update(&cancelled).unwrap();
            drop(file);
        });
        locked_rx.recv().unwrap();
        let started = std::time::Instant::now();
        let err = store.pause(&rec.id, Utc::now()).unwrap_err();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "waited for the holder ({:?})",
            started.elapsed()
        );
        holder.join().unwrap();
        assert!(
            matches!(err, PauseError::AlreadyTerminal(RunStatus::Cancelled)),
            "the cancel that landed under the lock wins: {err:?}"
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert_eq!(reloaded.error_message.as_deref(), Some("stop it"));
        assert!(
            !store.pause_marker_exists(&rec.id),
            "nothing of the pause landed"
        );
    }

    /// The gate sweep reaps from a record it listed earlier. A cancel that
    /// landed since is what the disk holds: re-read under the run lock, it
    /// is preserved — no `Failed`, no second terminal event — and the
    /// caller's copy is brought up to date.
    #[test]
    fn a_reap_preserves_an_on_disk_cancel() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let dead_pid = u32::MAX;
        assert!(!pid_is_running(dead_pid));
        let mut rec = sample_record("run_reap_vs_cancel");
        rec.status = RunStatus::Running;
        rec.runner_pid = Some(dead_pid);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        // What the sweep holds; the cancel lands after it listed the run.
        let mut listed = store.load(&rec.id).unwrap();
        store
            .cancel(&rec.id, "operator", "stop it", Utc::now())
            .unwrap();

        let reaped = store.reap_if_orphaned(&mut listed, Utc::now()).unwrap();
        assert!(!reaped, "a cancelled run is not an orphan");
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert_eq!(reloaded.error_message.as_deref(), Some("stop it"));
        assert!(
            matches!(
                last_event(&store, &rec.id),
                crate::executor::Event::RunCompleted {
                    status: RunStatus::Cancelled,
                    ..
                }
            ),
            "the cancel's terminal event stays the last one"
        );
        assert_eq!(
            listed.status,
            RunStatus::Cancelled,
            "the caller's copy follows the disk"
        );
    }

    /// A blocking-pool task that did not complete — it panicked, or the
    /// runtime cancelled it at shutdown — is an error to the caller, never
    /// a panic on the runtime thread.
    #[tokio::test]
    async fn blocking_maps_a_task_that_did_not_complete_to_an_error() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let out: Result<(), RunStoreError> = store
            .blocking(|_| -> Result<(), RunStoreError> { panic!("boom") })
            .await;
        match out {
            Err(e) => assert!(
                e.to_string().contains("run store task failed") && e.to_string().contains("panic"),
                "says what happened: {e}"
            ),
            Ok(()) => panic!("the task never completed; expected an error"),
        }
    }

    /// The resume's flip is a compare-and-swap: it writes only while the
    /// run still has the status it was loaded with. A `Paused` run flips
    /// to `Running`; one that was cancelled since is handed back as it is
    /// on disk, untouched, and a run loaded as `Cancelled` and resumed on
    /// purpose flips too.
    #[test]
    fn modify_if_status_writes_only_while_the_status_is_as_expected() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_cas_flip");
        rec.status = RunStatus::Paused;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let flipped = store
            .modify_if_status(&rec.id, RunStatus::Paused, |r| {
                r.status = RunStatus::Running;
                r.runner_pid = Some(4242);
            })
            .unwrap()
            .expect("still paused: written");
        assert_eq!(flipped.status, RunStatus::Running);
        assert_eq!(store.load(&rec.id).unwrap().runner_pid, Some(4242));

        // A cancel landed since the caller loaded it as `Paused`.
        store
            .cancel(&rec.id, "operator", "stop it", Utc::now())
            .unwrap();
        let ran = std::cell::Cell::new(false);
        let current = store
            .modify_if_status(&rec.id, RunStatus::Paused, |_| ran.set(true))
            .unwrap()
            .expect_err("cancelled since: not written");
        assert!(!ran.get(), "the closure never ran");
        assert_eq!(current.status, RunStatus::Cancelled);
        assert_eq!(current.error_message.as_deref(), Some("stop it"));
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert_eq!(reloaded.runner_pid, None, "untouched");

        // Resumed on purpose: loaded as `Cancelled`, expected `Cancelled`.
        let flipped = store
            .modify_if_status(&rec.id, RunStatus::Cancelled, |r| {
                r.status = RunStatus::Running;
            })
            .unwrap()
            .expect("an explicit resume of a cancelled run flips");
        assert_eq!(flipped.status, RunStatus::Running);

        assert!(matches!(
            store.modify_if_status("run_missing", RunStatus::Paused, |_| {}),
            Err(RunStoreError::NotFound(_))
        ));
    }

    /// `release_resume_claim` gives the lease back and touches nothing
    /// else: the pending marker (request, gate, approver, mode) stays for
    /// the resume worker, which can claim it again.
    #[test]
    fn release_resume_claim_gives_the_lease_back_and_keeps_the_marker() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_release_claim");
        rec.resume_requested_at = Some(now);
        rec.resume_gate_id = Some("gate_b".into());
        rec.resume_approver = Some("web".into());
        rec.resume_mode = Some("bypass".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        assert!(store.claim_resume(&rec.id, "sweep", now).unwrap());
        assert!(store.load(&rec.id).unwrap().resume_claimed_at.is_some());

        store.release_resume_claim(&rec.id).unwrap();

        let released = store.load(&rec.id).unwrap();
        assert_eq!(released.resume_claimed_at, None);
        assert_eq!(released.resume_claimed_by, None);
        assert_eq!(released.resume_requested_at, Some(now), "the marker stays");
        assert_eq!(released.resume_gate_id.as_deref(), Some("gate_b"));
        assert_eq!(released.resume_approver.as_deref(), Some("web"));
        assert_eq!(released.resume_mode.as_deref(), Some("bypass"));
        assert!(
            store.claim_resume(&rec.id, "worker", now).unwrap(),
            "the resume worker claims it next"
        );
        assert!(matches!(
            store.release_resume_claim("run_missing"),
            Err(RunStoreError::NotFound(_))
        ));
    }

    /// `clear_resume_if_marked_at` clears the marker the spawner read and
    /// no other: a marker written since the spawner's look (a web approve
    /// of another gate, overwriting request time, gate, approver and mode)
    /// is kept, and only the claim is given back.
    #[test]
    fn clear_resume_if_marked_at_clears_only_the_marker_that_was_read() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let read_at = Utc::now();
        let mut rec = sample_record("run_clear_if_marked");
        rec.resume_requested_at = Some(read_at);
        rec.resume_gate_id = Some("gate_a".into());
        rec.resume_approver = Some("web".into());
        rec.resume_mode = Some("ask".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        assert!(store.claim_resume(&rec.id, "worker", read_at).unwrap());

        // Overwritten since the spawner read it: kept, claim released.
        let since = read_at + chrono::Duration::seconds(1);
        let mut current = store.load(&rec.id).unwrap();
        current.resume_requested_at = Some(since);
        current.resume_gate_id = Some("gate_b".into());
        current.resume_approver = Some("web".into());
        current.resume_mode = Some("bypass".into());
        store.update(&current).unwrap();
        assert_eq!(
            store
                .clear_resume_if_marked_at(&rec.id, Some(read_at))
                .unwrap(),
            ResumeGiveBack::ClaimReleased
        );
        let kept = store.load(&rec.id).unwrap();
        assert_eq!(
            kept.resume_requested_at,
            Some(since),
            "the newer marker stays"
        );
        assert_eq!(kept.resume_gate_id.as_deref(), Some("gate_b"));
        assert_eq!(kept.resume_approver.as_deref(), Some("web"));
        assert_eq!(kept.resume_mode.as_deref(), Some("bypass"));
        assert_eq!(kept.resume_claimed_at, None, "the claim is given back");
        assert_eq!(kept.resume_claimed_by, None);

        // A spawner that read no marker clears none either.
        assert!(store.claim_resume(&rec.id, "worker", since).unwrap());
        assert_eq!(
            store.clear_resume_if_marked_at(&rec.id, None).unwrap(),
            ResumeGiveBack::ClaimReleased
        );
        let kept = store.load(&rec.id).unwrap();
        assert_eq!(kept.resume_requested_at, Some(since));
        assert_eq!(kept.resume_claimed_at, None);

        // Still the marker that was read: marker and claim cleared.
        assert!(store.claim_resume(&rec.id, "worker", since).unwrap());
        assert_eq!(
            store
                .clear_resume_if_marked_at(&rec.id, Some(since))
                .unwrap(),
            ResumeGiveBack::Cleared
        );
        let cleared = store.load(&rec.id).unwrap();
        assert_eq!(cleared.resume_requested_at, None);
        assert_eq!(cleared.resume_gate_id, None);
        assert_eq!(cleared.resume_approver, None);
        assert_eq!(cleared.resume_mode, None);
        assert_eq!(cleared.resume_claimed_at, None);
        assert_eq!(cleared.resume_claimed_by, None);

        // Nothing to clear: the claim alone is given back.
        assert!(store.claim_resume(&rec.id, "worker", since).unwrap());
        assert_eq!(
            store
                .clear_resume_if_marked_at(&rec.id, Some(since))
                .unwrap(),
            ResumeGiveBack::ClaimReleased
        );
        assert_eq!(store.load(&rec.id).unwrap().resume_claimed_at, None);

        assert!(matches!(
            store.clear_resume_if_marked_at("run_missing", Some(since)),
            Err(RunStoreError::NotFound(_))
        ));
    }

    /// A cancel that landed is left alone by the conditional clear too:
    /// its marker fields are not touched and the record is not rewritten.
    #[test]
    fn clear_resume_if_marked_at_leaves_a_cancelled_run_alone() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_clear_if_marked_cancelled");
        rec.status = RunStatus::Cancelled;
        rec.finished_at = Some(now);
        rec.resume_requested_at = Some(now);
        rec.resume_claimed_at = Some(now);
        rec.resume_claimed_by = Some("worker".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        assert_eq!(
            store.clear_resume_if_marked_at(&rec.id, Some(now)).unwrap(),
            ResumeGiveBack::Cancelled
        );
        let untouched = store.load(&rec.id).unwrap();
        assert_eq!(untouched.status, RunStatus::Cancelled);
        assert_eq!(untouched.resume_requested_at, Some(now));
        assert_eq!(untouched.resume_claimed_at, Some(now));
        assert_eq!(untouched.resume_claimed_by.as_deref(), Some("worker"));
    }

    /// A recorded decision with no runner, no marker and no live claim,
    /// older than a runner's grace, gets the resume marker set again (the
    /// sweep's re-request); the marker is then there for the resume worker
    /// and a second call writes nothing. Anything that means a runner is
    /// on its way or at work — a fresh decision, a marker, a live claim, a
    /// live runner — or a pause leaves the record alone.
    #[test]
    fn request_runner_for_stranded_decisions_marks_only_a_decision_nobody_is_applying() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let stale = now - RunStore::RESUME_LEASE - chrono::Duration::seconds(1);
        let decided = |at| GateDecision {
            step_id: "gate".into(),
            verdict: GateVerdict::Approved,
            via: "human".into(),
            approver: Some("web".into()),
            reason: None,
            decided_at: at,
        };
        let mut rec = sample_record("run_stranded");
        rec.status = RunStatus::Running;
        rec.gate_decisions = vec![decided(stale)];
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        assert!(store
            .request_runner_for_stranded_decisions(&rec.id, now)
            .unwrap());
        let marked = store.load(&rec.id).unwrap();
        assert_eq!(marked.resume_requested_at, Some(now));
        assert_eq!(marked.resume_approver.as_deref(), Some("sweep"));
        assert_eq!(marked.resume_gate_id, None);
        assert_eq!(marked.resume_mode, None);
        assert_eq!(marked.status, RunStatus::Running);
        assert_eq!(marked.gate_decisions.len(), 1);
        assert_eq!(store.list_pending_resume(now).unwrap().len(), 1);
        // The marker is there: a second call writes nothing.
        assert!(!store
            .request_runner_for_stranded_decisions(&rec.id, now)
            .unwrap());
        assert_eq!(store.load(&rec.id).unwrap().resume_requested_at, Some(now));

        // Parked at a sibling with a stranded decision: re-requested too.
        let mut parked = awaiting_record("run_stranded_parked");
        parked.gate_decisions = vec![decided(stale)];
        store.create(parked.clone(), SAMPLE_YAML).unwrap();
        assert!(store
            .request_runner_for_stranded_decisions(&parked.id, now)
            .unwrap());
        assert_eq!(
            store.load(&parked.id).unwrap().status,
            RunStatus::AwaitingApproval
        );

        // Left alone: a fresh decision (its runner is on its way).
        let mut fresh = sample_record("run_fresh");
        fresh.status = RunStatus::Running;
        fresh.gate_decisions = vec![decided(now - chrono::Duration::seconds(5))];
        store.create(fresh.clone(), SAMPLE_YAML).unwrap();
        assert!(!store
            .request_runner_for_stranded_decisions(&fresh.id, now)
            .unwrap());
        // Left alone: a live claim (a spawner is mid-flight, or backing off).
        let mut claimed = sample_record("run_claimed");
        claimed.status = RunStatus::Running;
        claimed.gate_decisions = vec![decided(stale)];
        claimed.resume_claimed_at = Some(now - chrono::Duration::seconds(5));
        claimed.resume_claimed_by = Some("worker".into());
        store.create(claimed.clone(), SAMPLE_YAML).unwrap();
        assert!(!store
            .request_runner_for_stranded_decisions(&claimed.id, now)
            .unwrap());
        // ... until that claim is stale.
        assert!(store
            .request_runner_for_stranded_decisions(
                &claimed.id,
                now + RunStore::RESUME_LEASE + chrono::Duration::seconds(1)
            )
            .unwrap());
        // Left alone: a live runner.
        let mut live = sample_record("run_live");
        live.status = RunStatus::Running;
        live.gate_decisions = vec![decided(stale)];
        live.runner_pid = Some(std::process::id());
        store.create(live.clone(), SAMPLE_YAML).unwrap();
        let _guard = store.register_runner(&live.id);
        assert!(!store
            .request_runner_for_stranded_decisions(&live.id, now)
            .unwrap());
        // Left alone: no decision, a pause, a terminal run.
        let mut none = sample_record("run_no_decision");
        none.status = RunStatus::Running;
        store.create(none.clone(), SAMPLE_YAML).unwrap();
        assert!(!store
            .request_runner_for_stranded_decisions(&none.id, now)
            .unwrap());
        for (id, status) in [
            ("run_paused_decision", RunStatus::Paused),
            ("run_done_decision", RunStatus::Completed),
        ] {
            let mut rec = sample_record(id);
            rec.status = status;
            rec.gate_decisions = vec![decided(stale)];
            store.create(rec.clone(), SAMPLE_YAML).unwrap();
            assert!(
                !store
                    .request_runner_for_stranded_decisions(id, now)
                    .unwrap(),
                "{id}"
            );
            assert_eq!(store.load(id).unwrap().resume_requested_at, None);
        }
        assert!(matches!(
            store.request_runner_for_stranded_decisions("run_missing", now),
            Err(RunStoreError::NotFound(_))
        ));
    }

    /// A re-request stamps the attempt on the record, and the next one
    /// waits a lease from the later of that stamp and the newest decision:
    /// after the worker consumed the marker and its child died, calls
    /// within the lease write nothing; a call after it re-requests again —
    /// and a decision older than the last attempt does not shorten the
    /// wait.
    #[test]
    fn request_runner_for_stranded_decisions_waits_a_lease_from_the_last_attempt() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let lease = RunStore::RESUME_LEASE;
        let mut rec = sample_record("run_stranded_backoff");
        rec.status = RunStatus::Running;
        rec.gate_decisions = vec![GateDecision {
            step_id: "gate".into(),
            verdict: GateVerdict::Rejected,
            via: "timeout".into(),
            approver: None,
            reason: Some("timed out".into()),
            decided_at: now - lease - chrono::Duration::seconds(1),
        }];
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        assert!(store
            .request_runner_for_stranded_decisions(&rec.id, now)
            .unwrap());
        let first = store.load(&rec.id).unwrap();
        assert_eq!(
            first.resume_rerequested_at,
            Some(now),
            "the attempt is stamped"
        );
        assert_eq!(first.resume_requested_at, Some(now));

        // The worker consumes the marker; the child dies without claiming.
        assert!(store.claim_resume(&rec.id, "worker", now).unwrap());
        assert_eq!(
            store.clear_resume_if_marked_at(&rec.id, Some(now)).unwrap(),
            ResumeGiveBack::Cleared
        );

        // Within the lease of the attempt: nothing, however old the decision.
        for later in [
            now + chrono::Duration::seconds(1),
            now + chrono::Duration::minutes(1),
            now + lease,
        ] {
            assert!(
                !store
                    .request_runner_for_stranded_decisions(&rec.id, later)
                    .unwrap(),
                "{later}"
            );
            let kept = store.load(&rec.id).unwrap();
            assert_eq!(kept.resume_requested_at, None);
            assert_eq!(kept.resume_rerequested_at, Some(now), "the stamp stays");
        }

        // Past the lease: re-requested, and the stamp moves.
        let retry_at = now + lease + chrono::Duration::seconds(1);
        assert!(store
            .request_runner_for_stranded_decisions(&rec.id, retry_at)
            .unwrap());
        let second = store.load(&rec.id).unwrap();
        assert_eq!(second.resume_rerequested_at, Some(retry_at));
        assert_eq!(second.resume_requested_at, Some(retry_at));
        assert_eq!(second.resume_approver.as_deref(), Some("sweep"));
        assert_eq!(second.gate_decisions.len(), 1, "the decision is untouched");
    }

    /// `modify_fields` writes its fields onto the record whatever its
    /// status — here a cancel that landed under the run lock while the
    /// writer waited for it: the cancel's status, message and terminal time
    /// stay exactly as written, and the fields land next to them. `false`
    /// from `modify` writes nothing.
    #[test]
    fn modify_fields_writes_onto_a_cancel_that_landed_under_the_run_lock() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_fields_vs_cancel");
        rec.status = RunStatus::Running;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let mut cancelled = rec.clone();
        cancelled.status = RunStatus::Cancelled;
        cancelled.error_message = Some("stop it".into());
        cancelled.finished_at = Some(Utc::now());
        let holder = another_process_writes_under_the_lock(
            tmp.path().to_path_buf(),
            cancelled.clone(),
            std::time::Duration::from_millis(200),
        );
        let started = std::time::Instant::now();
        let written = store
            .modify_fields(&rec.id, |r| {
                r.source_wake_id = Some("wake_1".into());
                r.backend_id = Some("local_worktree".into());
                true
            })
            .unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "waited for the cancel holding the lock ({:?})",
            started.elapsed()
        );
        holder.join().unwrap();
        assert_eq!(
            written.status,
            RunStatus::Cancelled,
            "modified the cancelled record"
        );
        let on_disk = store.load(&rec.id).unwrap();
        assert_eq!(on_disk.status, RunStatus::Cancelled);
        assert_eq!(on_disk.error_message.as_deref(), Some("stop it"));
        assert_eq!(on_disk.finished_at, cancelled.finished_at);
        assert_eq!(on_disk.source_wake_id.as_deref(), Some("wake_1"));
        assert_eq!(on_disk.backend_id.as_deref(), Some("local_worktree"));

        let before = std::fs::read(store.run_json(&rec.id)).unwrap();
        let untouched = store
            .modify_fields(&rec.id, |r| {
                r.worker_id = Some("not written".into());
                false
            })
            .unwrap();
        assert_eq!(untouched.worker_id.as_deref(), Some("not written"));
        assert_eq!(
            std::fs::read(store.run_json(&rec.id)).unwrap(),
            before,
            "`false`: nothing written"
        );
        assert!(matches!(
            store.modify_fields("run_missing", |_| true),
            Err(RunStoreError::NotFound(_))
        ));
    }

    /// Another process holds the run lock, writes `record` `after` the lock
    /// is taken, then releases. Returns once the lock is held.
    fn another_process_writes_under_the_lock(
        root: std::path::PathBuf,
        record: RunRecord,
        after: std::time::Duration,
    ) -> std::thread::JoinHandle<()> {
        let lock_path = root.join(&record.id).join("run.json.lock");
        let other_store = RunStore::new(root);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .unwrap();
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(after);
            other_store.update(&record).unwrap();
            drop(file);
        });
        locked_rx.recv().unwrap();
        holder
    }

    /// `claim_resume` and a concurrent cancel serialize on the run lock: the
    /// cancel lands first, and the claim — which waited for it — finds
    /// `Cancelled`, claims nothing and writes nothing, so the resume worker
    /// never resumes a cancelled run.
    #[test]
    fn a_claim_resume_waits_for_a_cancel_holding_the_run_lock_and_claims_nothing() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_claim_vs_cancel");
        rec.status = RunStatus::Paused;
        rec.resume_requested_at = Some(Utc::now());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let mut cancelled = rec.clone();
        cancelled.status = RunStatus::Cancelled;
        cancelled.error_message = Some("stop it".into());
        let holder = another_process_writes_under_the_lock(
            tmp.path().to_path_buf(),
            cancelled,
            std::time::Duration::from_millis(300),
        );
        let started = std::time::Instant::now();
        let claimed = store.claim_resume(&rec.id, "worker-1", Utc::now()).unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "waited for the holder ({:?})",
            started.elapsed()
        );
        holder.join().unwrap();
        assert!(!claimed, "a cancelled run is never claimed");
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert_eq!(reloaded.error_message.as_deref(), Some("stop it"));
        assert_eq!(reloaded.resume_claimed_at, None);
        assert_eq!(reloaded.resume_claimed_by, None);
    }

    /// `clear_resume` after the spawned child's flip: the child's `Running`
    /// and `runner_pid` landed under the lock while the worker's clear
    /// waited; the clear then touches only its own fields on the record as
    /// it is now.
    #[test]
    fn a_clear_resume_keeps_the_child_s_flip_that_landed_under_the_run_lock() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_clear_vs_flip");
        rec.status = RunStatus::Paused;
        rec.runner_pid = None;
        rec.resume_requested_at = Some(Utc::now());
        rec.resume_claimed_at = Some(Utc::now());
        rec.resume_claimed_by = Some("worker-1".into());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        // The child flips to Running with its pid and leaves the markers
        // (it does not own them).
        let mut flipped = rec.clone();
        flipped.status = RunStatus::Running;
        flipped.runner_pid = Some(4242);
        let holder = another_process_writes_under_the_lock(
            tmp.path().to_path_buf(),
            flipped,
            std::time::Duration::from_millis(300),
        );
        let started = std::time::Instant::now();
        store.clear_resume(&rec.id, Utc::now()).unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "waited for the holder ({:?})",
            started.elapsed()
        );
        holder.join().unwrap();
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(
            reloaded.status,
            RunStatus::Running,
            "the child's flip stays"
        );
        assert_eq!(reloaded.runner_pid, Some(4242), "and its pid");
        assert_eq!(
            reloaded.resume_requested_at, None,
            "the markers are cleared"
        );
        assert_eq!(reloaded.resume_claimed_at, None);
        assert_eq!(reloaded.resume_claimed_by, None);
    }

    /// The expiry re-decides under the lock: a run cancelled (an awaiting
    /// run's cancel rejects it) since the caller listed it as overdue is
    /// left alone — no `Failed`, no second terminal event — and the
    /// caller's copy follows the disk.
    #[test]
    fn an_expiry_preserves_a_reject_that_landed_since_the_record_was_listed() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = awaiting_set_record_for_timeout("run_expire_vs_cancel", now);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let mut listed = store.load(&rec.id).unwrap();
        // Another process rejected it since (what its cancel does to an
        // awaiting run).
        let mut rejected = rec.clone();
        rejected.status = RunStatus::Rejected;
        rejected.awaiting.clear();
        rejected.sync_awaiting_compat();
        rejected.error_message = Some("rejected: stop it".into());
        RunStore::new(tmp.path().to_path_buf())
            .update(&rejected)
            .unwrap();

        let expired = store
            .expire_if_overdue(&mut listed, now, Some(TimeoutAction::Fail))
            .unwrap();
        assert_eq!(expired, None, "nothing to expire: rejected meanwhile");
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
        assert_eq!(
            reloaded.error_message.as_deref(),
            Some("rejected: stop it"),
            "the reject is untouched"
        );
        let events = std::fs::read_to_string(store.run_dir(&rec.id).join("events.jsonl"))
            .unwrap_or_default();
        assert!(
            !events.contains("approval expired"),
            "no expiry event was appended: {events}"
        );
        assert_eq!(
            listed.status,
            RunStatus::Rejected,
            "the caller's copy follows the disk"
        );
    }

    /// `approve_gate` and a concurrent reject (an awaiting run's cancel)
    /// serialize on the run lock: the reject lands first, and the approve —
    /// which waited for it — finds the run no longer awaiting, refuses, and
    /// writes nothing.
    #[test]
    fn an_approve_waits_for_a_reject_holding_the_run_lock_and_refuses() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_approve_vs_reject");
        rec.status = RunStatus::AwaitingApproval;
        rec.awaiting = vec![AwaitingGate {
            step_id: "deploy".into(),
            prompt: Some("ok?".into()),
            since: now,
            expires_at: None,
        }];
        rec.sync_awaiting_compat();
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let mut rejected = rec.clone();
        rejected.status = RunStatus::Rejected;
        rejected.awaiting.clear();
        rejected.sync_awaiting_compat();
        rejected.error_message = Some("rejected: stop it".into());
        let holder = another_process_writes_under_the_lock(
            tmp.path().to_path_buf(),
            rejected,
            std::time::Duration::from_millis(300),
        );
        let started = std::time::Instant::now();
        let err = store.approve_gate(&rec.id, "matt", now, None).unwrap_err();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(200),
            "waited for the holder ({:?})",
            started.elapsed()
        );
        holder.join().unwrap();
        assert!(
            matches!(err, ApprovalError::NotAwaiting(ref s) if s == "rejected"),
            "the reject that landed under the lock wins: {err:?}"
        );
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
        assert_eq!(reloaded.error_message.as_deref(), Some("rejected: stop it"));
    }

    /// The per-gate expiry re-decides under the lock too: a run rejected
    /// since the sweep listed its gate as overdue is left alone — no
    /// `Failed`, no expiry event — and the caller's copy follows the disk.
    #[test]
    fn a_gate_expiry_preserves_a_reject_that_landed_since_the_record_was_listed() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let rec = awaiting_set_record_for_timeout("run_gate_expire_vs_cancel", now);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        let mut listed = store.load(&rec.id).unwrap();
        let mut rejected = rec.clone();
        rejected.status = RunStatus::Rejected;
        rejected.awaiting.clear();
        rejected.sync_awaiting_compat();
        rejected.error_message = Some("rejected: stop it".into());
        RunStore::new(tmp.path().to_path_buf())
            .update(&rejected)
            .unwrap();

        let expired = store
            .expire_gate_if_overdue(&mut listed, "deploy", now, Some(TimeoutAction::Fail))
            .unwrap();
        assert_eq!(expired, None, "nothing to expire: rejected meanwhile");
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
        assert_eq!(reloaded.error_message.as_deref(), Some("rejected: stop it"));
        let events = std::fs::read_to_string(store.run_dir(&rec.id).join("events.jsonl"))
            .unwrap_or_default();
        assert!(!events.contains("approval expired"), "{events}");
        assert_eq!(listed.status, RunStatus::Rejected);
    }

    /// A cancelled run is never claimed for a resume.
    #[test]
    fn claim_resume_never_claims_a_cancelled_run() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_claim_cancelled");
        rec.status = RunStatus::Cancelled;
        rec.resume_requested_at = Some(Utc::now());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        assert!(!store.claim_resume(&rec.id, "worker-1", Utc::now()).unwrap());
        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert_eq!(reloaded.resume_claimed_at, None);
    }

    #[test]
    fn cancel_running_does_not_signal_self() {
        // Regression: a web-approved gate is resumed in-process inside
        // `cp serve`, so the run's `runner_pid` can be the cp-serve PID
        // (== this process). Cancel must mark it `Cancelled` WITHOUT
        // SIGTERMing itself — otherwise it would kill the control plane.
        // Proof: if the guard were missing, SIGTERM to this test process
        // would terminate the test run; instead the assertions below run.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_cancel_self_pid");
        rec.status = RunStatus::Running;
        rec.runner_pid = Some(std::process::id());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let outcome = store.cancel(&rec.id, "matt", "stop it", now).unwrap();
        // The self pid is live, so `was_running` reflects that; the
        // `pid` echoed back is the recorded runner_pid (pre-clear).
        assert_eq!(
            outcome,
            CancelOutcome::MarkedCancelled {
                pid: Some(std::process::id()),
                was_running: true,
            }
        );

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Cancelled);
        assert!(reloaded.runner_pid.is_none());

        // Critically: we reached this line, which means the test process
        // was NOT terminated by a self-directed SIGTERM.
    }

    #[test]
    fn cancel_awaiting_approval_rejects() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_cancel_awaiting");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let outcome = store
            .cancel(&rec.id, "matt", "not now", Utc::now())
            .unwrap();
        assert_eq!(outcome, CancelOutcome::RejectedAwaitingApproval);

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Rejected);
        assert!(reloaded.error_message.unwrap().contains("not now"));
    }

    // Store-side terminal transitions (cancel / reject / approval expiry)
    // happen when no runner process is alive to emit a terminal event, so
    // the store must append one to events.jsonl itself — otherwise live
    // views tailing the log (SSE firehose → Situation Room) never observe
    // the transition and show the run as running forever.
    fn last_event(store: &RunStore, run_id: &str) -> crate::executor::Event {
        let body = std::fs::read_to_string(store.run_dir(run_id).join("events.jsonl"))
            .expect("events.jsonl should exist after a store-side terminal transition");
        serde_json::from_str(body.lines().last().expect("at least one event line"))
            .expect("terminal event line parses")
    }

    #[test]
    fn cancel_running_appends_terminal_event() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut rec = sample_record("run_cancel_event");
        rec.status = RunStatus::Running;
        rec.runner_pid = None;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store.cancel(&rec.id, "matt", "stop it", now).unwrap();

        match last_event(&store, &rec.id) {
            crate::executor::Event::RunCompleted { run_id, status, .. } => {
                assert_eq!(run_id, rec.id);
                assert_eq!(status, RunStatus::Cancelled);
            }
            other => panic!("expected RunCompleted(cancelled), got {other:?}"),
        }
    }

    #[test]
    fn reject_appends_terminal_event() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let rec = awaiting_record("run_reject_event");
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        store
            .reject(&rec.id, "matt", "not now", Utc::now())
            .unwrap();

        match last_event(&store, &rec.id) {
            crate::executor::Event::RunCompleted { run_id, status, .. } => {
                assert_eq!(run_id, rec.id);
                assert_eq!(status, RunStatus::Rejected);
            }
            other => panic!("expected RunCompleted(rejected), got {other:?}"),
        }
    }

    #[test]
    fn expire_if_overdue_appends_terminal_event() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = awaiting_record("run_expire_event");
        rec.expires_at = Some(Utc::now() - chrono::Duration::minutes(1));
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = store.load(&rec.id).unwrap();
        assert!(store
            .expire_if_overdue(&mut loaded, Utc::now(), None)
            .unwrap()
            .is_some());

        match last_event(&store, &rec.id) {
            crate::executor::Event::RunFailed { run_id, error, .. } => {
                assert_eq!(run_id, rec.id);
                assert!(error.contains("approval expired"), "error: {error}");
            }
            other => panic!("expected RunFailed(expired), got {other:?}"),
        }
    }

    /// The liveness probe must answer without spawning a process. The old
    /// `/bin/kill -0` shell-out cost a fork+exec per pid on an
    /// unpaginated, polled list path, and leaked the child's
    /// `kill: <pid>: No such process` onto the operator's terminal. This
    /// pins the observable contract of the syscall version: our own pid is
    /// alive, a pid that cannot exist is not, and neither answer requires
    /// `/bin/kill` to be on disk.
    #[test]
    fn pid_is_running_answers_without_a_subprocess() {
        assert!(
            pid_is_running(std::process::id()),
            "this test's own process must read as alive"
        );
        assert!(
            !pid_is_running(u32::MAX),
            "u32::MAX exceeds i32 pid range and can never name a process"
        );
        assert!(
            !pid_is_running(0),
            "pid 0 means `our whole process group` to kill(2) and must never \
             be treated as a live runner"
        );
    }

    /// A runner that exited but was never reaped (its launcher died, and
    /// PID 1 reaps nothing) is not running: a run it left `Running` is
    /// orphaned.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unreaped_runner_is_not_running() {
        let mut exited = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = exited.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !is_zombie(pid) {
            assert!(std::time::Instant::now() < deadline, "{pid} never exited");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!pid_is_running(pid));

        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_reap_zombie_pid");
        rec.status = RunStatus::Running;
        rec.runner_pid = Some(pid);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();
        assert!(store.reap_if_orphaned(&mut rec, Utc::now()).unwrap());
        assert_eq!(rec.status, RunStatus::Failed);
        exited.wait().unwrap();
    }

    #[test]
    fn reap_if_orphaned_finalizes_dead_pid_running_run() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        // u32::MAX is not a valid pid on any supported platform (see
        // `resume_blocked_by_live_runner_covers_all_cases` in
        // rupu-cli/src/cmd/workflow.rs for the same convention).
        let dead_pid = u32::MAX;
        assert!(!pid_is_running(dead_pid));
        let mut rec = sample_record("run_reap_dead_pid");
        rec.status = RunStatus::Running;
        rec.runner_pid = Some(dead_pid);
        rec.active_step_id = Some("step_a".into());
        rec.active_step_agent = Some("agent_a".into());
        rec.active_step_transcript_path = Some(PathBuf::from("/tmp/step_a.jsonl"));
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = store.load(&rec.id).unwrap();
        let reaped = store.reap_if_orphaned(&mut loaded, now).unwrap();
        assert!(reaped);

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Failed);
        assert!(reloaded.status.is_terminal());
        assert_eq!(reloaded.finished_at, Some(now));
        let err = reloaded.error_message.expect("error message set");
        assert!(err.contains(&dead_pid.to_string()), "error: {err}");
        // The reaper is called by both the gate sweep and an operator's
        // `workflow resume`; the reason must not name either actor.
        assert!(err.contains("no longer alive"), "error: {err}");
        assert!(!err.contains("gate sweep"), "error names an actor: {err}");
        assert_eq!(
            reloaded
                .cause
                .as_ref()
                .and_then(rupu_transcript::StopCause::of),
            Some(rupu_transcript::StopCause::RunnerDied),
            "a dead runner is no failure of the run's own"
        );
        assert!(reloaded.runner_pid.is_none());
        assert!(reloaded.active_step_id.is_none());
        assert!(reloaded.active_step_agent.is_none());
        assert!(reloaded.active_step_transcript_path.is_none());

        match last_event(&store, &rec.id) {
            crate::executor::Event::RunFailed { run_id, error, .. } => {
                assert_eq!(run_id, rec.id);
                assert!(error.contains(&dead_pid.to_string()), "error: {error}");
            }
            other => panic!("expected RunFailed(orphan), got {other:?}"),
        }
    }

    #[test]
    fn reap_if_orphaned_does_not_reap_live_self_pid() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_reap_live_pid");
        rec.status = RunStatus::Running;
        rec.runner_pid = Some(std::process::id());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = store.load(&rec.id).unwrap();
        let reaped = store.reap_if_orphaned(&mut loaded, Utc::now()).unwrap();
        assert!(!reaped);

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
    }

    #[test]
    fn reap_if_orphaned_does_not_reap_running_with_no_pid() {
        // Mid-handoff guard: a Running run whose runner_pid hasn't been
        // written yet is not an orphan.
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_reap_no_pid");
        rec.status = RunStatus::Running;
        rec.runner_pid = None;
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = store.load(&rec.id).unwrap();
        let reaped = store.reap_if_orphaned(&mut loaded, Utc::now()).unwrap();
        assert!(!reaped);

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Running);
    }

    #[test]
    fn reap_if_orphaned_does_not_reap_terminal_run() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_reap_terminal");
        rec.status = RunStatus::Completed;
        rec.finished_at = Some(Utc::now());
        rec.runner_pid = Some(u32::MAX);
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let mut loaded = store.load(&rec.id).unwrap();
        let reaped = store.reap_if_orphaned(&mut loaded, Utc::now()).unwrap();
        assert!(!reaped);

        let reloaded = store.load(&rec.id).unwrap();
        assert_eq!(reloaded.status, RunStatus::Completed);
    }

    /// A runner that cannot make its own last write (its task panicked)
    /// finalizes its in-flight run `Failed` with the terminal event, as
    /// the orphan reaper would once its process died — and leaves any
    /// other status alone: a cancel that landed, a gate it parked at, a
    /// pause, a run already over.
    #[test]
    fn fail_in_flight_finalizes_only_a_pending_or_running_run() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let now = Utc::now();
        let mut running = sample_record("run_fail_in_flight_running");
        running.status = RunStatus::Running;
        running.runner_pid = Some(std::process::id());
        running.active_step_id = Some("step_a".into());
        running.active_step_agent = Some("agent_a".into());
        running.active_step_transcript_path = Some(PathBuf::from("/tmp/step_a.jsonl"));
        store.create(running.clone(), SAMPLE_YAML).unwrap();

        assert!(store
            .fail_in_flight(&running.id, "workflow runner panicked: boom", now)
            .unwrap());

        let failed = store.load(&running.id).unwrap();
        assert_eq!(failed.status, RunStatus::Failed);
        assert_eq!(failed.finished_at, Some(now));
        assert_eq!(
            failed.error_message.as_deref(),
            Some("workflow runner panicked: boom")
        );
        assert_eq!(
            failed.cause, None,
            "a panicked runner is the run's own failure"
        );
        assert!(failed.runner_pid.is_none());
        assert!(failed.active_step_id.is_none());
        assert!(failed.active_step_agent.is_none());
        assert!(failed.active_step_transcript_path.is_none());
        match last_event(&store, &running.id) {
            crate::executor::Event::RunFailed { run_id, error, .. } => {
                assert_eq!(run_id, running.id);
                assert_eq!(error, "workflow runner panicked: boom");
            }
            other => panic!("expected RunFailed, got {other:?}"),
        }

        // A run another runner has taken since — its process alive — is
        // that runner's to end: neither failed nor stripped of its pid.
        let mut other_runner = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut taken = sample_record("run_fail_in_flight_taken");
        taken.status = RunStatus::Running;
        taken.runner_pid = Some(other_runner.id());
        store.create(taken.clone(), SAMPLE_YAML).unwrap();
        let kept = store.fail_in_flight(&taken.id, "boom", now);
        let reloaded = store.load(&taken.id).unwrap();
        let _ = other_runner.kill();
        let _ = other_runner.wait();
        assert!(!kept.unwrap(), "a live runner's run is not failed");
        assert_eq!(reloaded.status, RunStatus::Running);
        assert_eq!(reloaded.runner_pid, Some(other_runner.id()));
        assert_eq!(reloaded.error_message, None);

        for status in [
            RunStatus::Cancelled,
            RunStatus::AwaitingApproval,
            RunStatus::Paused,
            RunStatus::Completed,
        ] {
            let mut rec = sample_record(&format!("run_fail_in_flight_{}", status.as_str()));
            rec.status = status;
            store.create(rec.clone(), SAMPLE_YAML).unwrap();
            assert!(
                !store.fail_in_flight(&rec.id, "boom", now).unwrap(),
                "{status:?}"
            );
            let kept = store.load(&rec.id).unwrap();
            assert_eq!(kept.status, status);
            assert_eq!(kept.error_message, None, "{status:?}");
        }
    }

    #[test]
    fn cancel_terminal_run_errors() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        let mut rec = sample_record("run_cancel_terminal");
        rec.status = RunStatus::Completed;
        rec.finished_at = Some(Utc::now());
        store.create(rec.clone(), SAMPLE_YAML).unwrap();

        let err = store
            .cancel(&rec.id, "matt", "too late", Utc::now())
            .unwrap_err();
        assert!(matches!(
            err,
            CancelError::AlreadyTerminal(RunStatus::Completed)
        ));
    }

    #[test]
    fn archive_moves_run_out_of_list_and_restore_brings_it_back() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let mut rec = sample_record("run_01ARCHIVE");
        rec.status = RunStatus::Completed;
        store.create(rec.clone(), "x").unwrap();
        assert_eq!(store.list().unwrap().len(), 1);

        store.archive(&rec.id).unwrap();
        assert_eq!(
            store.list().unwrap().len(),
            0,
            "archived run leaves active list"
        );
        let archived = store.list_archived().unwrap();
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].id, rec.id);
        // The archive dir is a sibling of the runs dir.
        assert!(tmp
            .path()
            .join("runs-archive")
            .join(&rec.id)
            .join("run.json")
            .is_file());

        store.restore(&rec.id).unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.list_archived().unwrap().len(), 0);
    }

    #[test]
    fn archive_requires_terminal_status() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let mut rec = sample_record("run_01RUNNING");
        rec.status = RunStatus::Running;
        store.create(rec.clone(), "x").unwrap();
        match store.archive(&rec.id) {
            Err(RunStoreError::NotTerminal(_)) => {}
            other => panic!("expected NotTerminal, got {other:?}"),
        }
        // Still listed, untouched.
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn delete_removes_from_either_scope_and_then_404s() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let mut rec = sample_record("run_01DELETE");
        rec.status = RunStatus::Failed;
        store.create(rec.clone(), "x").unwrap();

        store.delete(&rec.id).unwrap();
        assert!(!tmp.path().join("runs").join(&rec.id).exists());
        match store.delete(&rec.id) {
            Err(RunStoreError::NotFound(_)) => {}
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn archive_missing_run_is_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        match store.archive("run_NOPE") {
            Err(RunStoreError::NotFound(_)) => {}
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    /// Task 4: `UnitCheckpoint` round-trips `host: Some(...)` through JSON
    /// without loss, and `host: None` is omitted from the serialized form
    /// (backward-compatible with older checkpoint files that lack the field).
    #[test]
    fn unit_checkpoint_host_serde_round_trip() {
        let cp = UnitCheckpoint {
            step_id: "scan_each".into(),
            index: 0,
            item: serde_json::json!("src/lib.rs"),
            run_id: "run_host_test".into(),
            transcript_path: PathBuf::from("/tmp/run_host_test.jsonl"),
            output: "done".into(),
            success: true,
            finished_at: Utc::now(),
            host: Some("h1".into()),
            codename: None,
            cause: None,
            error: None,
        };

        // Serializes with the host field present.
        let val = serde_json::to_value(&cp).expect("serialize");
        assert_eq!(
            val["host"].as_str(),
            Some("h1"),
            "host should round-trip through JSON"
        );

        // Deserializes back with host intact.
        let back: UnitCheckpoint = serde_json::from_value(val).expect("deserialize");
        assert_eq!(back.host.as_deref(), Some("h1"));
        assert_eq!(back.index, 0);
        assert_eq!(back.step_id, "scan_each");

        // None host: field is absent from JSON (skip_serializing_if).
        let cp_local = UnitCheckpoint { host: None, ..cp };
        let val_local = serde_json::to_value(&cp_local).expect("serialize local");
        assert!(
            val_local.get("host").is_none(),
            "host field must be absent when None"
        );
        // Old checkpoint without `host` key deserializes to None.
        let back_local: UnitCheckpoint =
            serde_json::from_value(val_local).expect("deserialize local");
        assert_eq!(back_local.host, None);
    }

    #[test]
    fn step_result_record_host_round_trips_and_defaults_absent() {
        let legacy = r#"{"step_id":"s","run_id":"r","transcript_path":"/t.jsonl","output":"","success":true,"skipped":false,"rendered_prompt":"","finished_at":"2026-09-04T00:00:00Z"}"#;
        let rec: StepResultRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.host, None);
        let json = serde_json::to_string(&rec).unwrap();
        assert!(!json.contains("\"host\""), "absent, not null: {json}");
        let mut placed = rec.clone();
        placed.host = Some("h1".into());
        let back: StepResultRecord =
            serde_json::from_str(&serde_json::to_string(&placed).unwrap()).unwrap();
        assert_eq!(back.host.as_deref(), Some("h1"));
    }

    #[test]
    fn trigger_is_event_when_a_vendor_event_is_attached() {
        let mut r = sample_record("run_trigger_event");
        r.event = Some(serde_json::json!({"action": "opened"}));
        assert_eq!(r.trigger_str(), "event");
    }

    #[test]
    fn trigger_is_cron_when_woken_from_the_durable_queue() {
        let mut r = sample_record("run_trigger_cron");
        r.source_wake_id = Some("wake_1".into());
        assert_eq!(r.trigger_str(), "cron");
    }

    #[test]
    fn trigger_is_manual_by_default() {
        let r = sample_record("run_trigger_manual");
        assert_eq!(r.trigger_str(), "manual");
    }

    #[test]
    fn event_wins_over_wake_id() {
        // An event-triggered run may also carry a wake id. Event is checked
        // first in the original (api/runs.rs:345); preserve that precedence
        // exactly — flipping it would silently re-bucket runs in the dashboard.
        let mut r = sample_record("run_trigger_both");
        r.event = Some(serde_json::json!({}));
        r.source_wake_id = Some("wake_1".into());
        assert_eq!(r.trigger_str(), "event");
    }

    // ── sub-run enumeration ─────────────────────────────────────────────

    #[test]
    fn sub_run_ids_lists_direct_children() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        store
            .create(sample_record("run_parent"), "name: wf\nsteps: []\n")
            .unwrap();

        let (child_a, _) = store.create_sub_run("run_parent", "agent-a").unwrap();
        let (child_b, _) = store.create_sub_run("run_parent", "agent-b").unwrap();

        let mut ids = store.sub_run_ids("run_parent");
        ids.sort();
        let mut expected = vec![child_a, child_b];
        expected.sort();
        assert_eq!(ids, expected);
    }

    #[test]
    fn sub_run_ids_of_a_run_with_no_sub_runs_is_empty_not_an_error() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        store
            .create(sample_record("run_lonely"), "name: wf\nsteps: []\n")
            .unwrap();

        assert!(store.sub_run_ids("run_lonely").is_empty());
        assert!(store.sub_run_ids("run_never_existed").is_empty());
    }

    /// The decisive nested case: a sub-agent that itself dispatches a
    /// sub-agent. `create_sub_run`'s own directory scheme keys a level's
    /// `sub/` directory off that level's bare id (see its doc comment),
    /// not off the physical parent path, so the grandchild's dir lives at
    /// `<root>/<child_id>/sub/<grandchild_id>/` — a location
    /// `sub_run_ids_recursive` must re-query per discovered id, not reach
    /// by walking the literal filesystem tree from the parent's own dir.
    #[test]
    fn sub_run_ids_recursive_reaches_a_grandchild() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        store
            .create(sample_record("run_root"), "name: wf\nsteps: []\n")
            .unwrap();

        let (child, _) = store.create_sub_run("run_root", "agent-a").unwrap();
        let (grandchild, _) = store.create_sub_run(&child, "agent-b").unwrap();

        let ids = store.sub_run_ids_recursive("run_root");
        assert!(ids.contains(&child), "expected {child} in {ids:?}");
        assert!(
            ids.contains(&grandchild),
            "expected {grandchild} in {ids:?}"
        );
        assert_eq!(ids.len(), 2, "no duplicates, no unrelated ids: {ids:?}");
    }

    #[test]
    fn sub_run_ids_recursive_reaches_a_great_grandchild() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        store
            .create(sample_record("run_root"), "name: wf\nsteps: []\n")
            .unwrap();

        let (c1, _) = store.create_sub_run("run_root", "a1").unwrap();
        let (c2, _) = store.create_sub_run(&c1, "a2").unwrap();
        let (c3, _) = store.create_sub_run(&c2, "a3").unwrap();

        let ids = store.sub_run_ids_recursive("run_root");
        assert!(ids.contains(&c1));
        assert!(ids.contains(&c2));
        assert!(ids.contains(&c3));
    }

    /// A second, unrelated parent's sub-run must never appear when
    /// enumerating the first parent's tree — the attribution-safety
    /// property this whole feature depends on (sub-run ids are ULIDs, so
    /// this also proves there's no accidental string-prefix matching
    /// anywhere in the walk).
    #[test]
    fn sub_run_ids_recursive_does_not_cross_into_a_different_parents_tree() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        store
            .create(sample_record("run_a"), "name: wf\nsteps: []\n")
            .unwrap();
        store
            .create(sample_record("run_b"), "name: wf\nsteps: []\n")
            .unwrap();

        let (child_a, _) = store.create_sub_run("run_a", "agent").unwrap();
        let (child_b, _) = store.create_sub_run("run_b", "agent").unwrap();

        let ids_a = store.sub_run_ids_recursive("run_a");
        assert!(ids_a.contains(&child_a));
        assert!(!ids_a.contains(&child_b));
    }

    /// A hand-edited (or symlink-produced) cycle in the `sub/` directory
    /// graph must not hang the enumeration. Constructed directly on disk
    /// (not through `create_sub_run`, which can never produce a cycle on
    /// its own) since this is exactly the "don't trust the data" case the
    /// task calls out.
    #[test]
    fn sub_run_ids_recursive_terminates_on_a_cycle() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        store
            .create(sample_record("run_root"), "name: wf\nsteps: []\n")
            .unwrap();

        // run_root -> A -> B -> A (cycle back to A).
        std::fs::create_dir_all(tmp.path().join("run_root").join("sub").join("A")).unwrap();
        std::fs::create_dir_all(tmp.path().join("A").join("sub").join("B")).unwrap();
        std::fs::create_dir_all(tmp.path().join("B").join("sub").join("A")).unwrap();

        let ids = store.sub_run_ids_recursive("run_root");
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(
            sorted,
            vec!["A".to_string(), "B".to_string()],
            "cycle must be visited once each, not hang or duplicate: {ids:?}"
        );
    }

    /// A chain of distinct ids (not a repeated id, so the visited-set
    /// guard alone wouldn't stop it) deeper than any real dispatch tree
    /// should ever reach must still terminate rather than recurse without
    /// bound.
    #[test]
    fn sub_run_ids_recursive_terminates_on_pathological_depth() {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::new(tmp.path().to_path_buf());
        store
            .create(sample_record("run_root"), "name: wf\nsteps: []\n")
            .unwrap();

        let mut prev = "run_root".to_string();
        for i in 0..500 {
            let next = format!("depth_{i}");
            std::fs::create_dir_all(tmp.path().join(&prev).join("sub").join(&next)).unwrap();
            prev = next;
        }

        // Must return promptly (no hang) with a bounded, non-empty result.
        let ids = store.sub_run_ids_recursive("run_root");
        assert!(!ids.is_empty());
        assert!(
            ids.len() < 500,
            "recursion must stop well short of the full pathological chain: {} ids",
            ids.len()
        );
    }

    fn refusal_cause() -> rupu_transcript::OutcomeRecord {
        rupu_transcript::OutcomeRecord {
            id: "o1".into(),
            class: "refusal".into(),
            severity: rupu_transcript::Severity::Error,
            title: "refused".into(),
            detail: Some("declined the request".into()),
            error_class: None,
            wire: serde_json::Value::Null,
        }
    }

    #[test]
    fn step_result_record_error_and_cause_round_trip_and_legacy_parses() {
        let legacy = r#"{"step_id":"s","run_id":"r","transcript_path":"/t.jsonl","output":"","success":false,"skipped":false,"rendered_prompt":"","finished_at":"2026-10-02T00:00:00Z"}"#;
        let rec: StepResultRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.error, None);
        assert_eq!(rec.cause, None);
        let json = serde_json::to_string(&rec).unwrap();
        assert!(!json.contains("\"error\""), "absent, not null: {json}");
        assert!(!json.contains("\"cause\""), "absent, not null: {json}");

        let mut failed = rec.clone();
        failed.error = Some("agent run ended in status Error (refused)".into());
        failed.cause = Some(refusal_cause());
        let back: StepResultRecord =
            serde_json::from_str(&serde_json::to_string(&failed).unwrap()).unwrap();
        assert_eq!(back.error, failed.error);
        assert_eq!(back.cause, Some(refusal_cause()));

        // Both fields survive the runtime round trip the resume path takes.
        let runtime = crate::runner::StepResult::from(&back);
        assert_eq!(runtime.error, failed.error);
        assert_eq!(runtime.cause.as_deref(), Some(&refusal_cause()));
        let again = StepResultRecord::from(&runtime);
        assert_eq!(again.error, failed.error);
        assert_eq!(again.cause, Some(refusal_cause()));
    }

    #[test]
    fn step_result_record_started_at_round_trips_and_legacy_reads_none() {
        // A record written before the field existed reads as `None`, and a
        // `None` record writes no key at all.
        let legacy = r#"{"step_id":"s","run_id":"r","transcript_path":"/t.jsonl","output":"","success":true,"skipped":false,"rendered_prompt":"","finished_at":"2026-10-22T10:05:00Z"}"#;
        let rec: StepResultRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.started_at, None);
        let json = serde_json::to_string(&rec).unwrap();
        assert!(!json.contains("started_at"), "absent, not null: {json}");

        let started = DateTime::parse_from_rfc3339("2026-10-22T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let timed = StepResultRecord {
            started_at: Some(started),
            ..rec
        };
        let json = serde_json::to_string(&timed).unwrap();
        assert!(
            json.contains(r#""started_at":"2026-10-22T10:00:00Z""#),
            "{json}"
        );
        let back: StepResultRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.started_at, Some(started));

        // It survives the runtime round trip the resume path takes.
        let runtime = crate::runner::StepResult::from(&back);
        assert_eq!(runtime.started_at, Some(started));
        assert_eq!(StepResultRecord::from(&runtime).started_at, Some(started));
    }

    #[test]
    fn item_result_record_error_and_cause_survive_conversion() {
        let item = crate::runner::ItemResult {
            index: 0,
            item: serde_json::json!("a.rs"),
            sub_id: String::new(),
            rendered_prompt: String::new(),
            run_id: "run_U".into(),
            transcript_path: PathBuf::from("/t.jsonl"),
            output: String::new(),
            success: false,
            is_fixer: false,
            codename: None,
            error: Some("refused".into()),
            cause: Some(refusal_cause()),
        };
        let rec = ItemResultRecord::from(&item);
        let back: ItemResultRecord =
            serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
        assert_eq!(back.error.as_deref(), Some("refused"));
        assert_eq!(back.cause, Some(refusal_cause()));
        let runtime = crate::runner::ItemResult::from(&back);
        assert_eq!(runtime.error.as_deref(), Some("refused"));
        assert_eq!(runtime.cause, Some(refusal_cause()));
    }

    #[test]
    fn unit_checkpoint_error_and_cause_round_trip_and_legacy_parses() {
        let legacy = r#"{"step_id":"s","index":0,"item":1,"run_id":"run_X","transcript_path":"/t","output":"","success":false,"finished_at":"2026-10-02T00:00:00Z"}"#;
        let cp: UnitCheckpoint = serde_json::from_str(legacy).unwrap();
        assert_eq!(cp.error, None);
        assert_eq!(cp.cause, None);
        assert_eq!(serde_json::to_string(&cp).unwrap(), legacy);

        let failed = UnitCheckpoint {
            error: Some("refused".into()),
            cause: Some(refusal_cause()),
            ..cp
        };
        let back: UnitCheckpoint =
            serde_json::from_str(&serde_json::to_string(&failed).unwrap()).unwrap();
        assert_eq!(back.error.as_deref(), Some("refused"));
        assert_eq!(back.cause, Some(refusal_cause()));
    }

    #[test]
    fn run_record_cause_round_trips_and_is_absent_when_none() {
        let mut r = sample_record("run_cause");
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("\"cause\""), "absent, not null: {json}");
        r.cause = Some(refusal_cause());
        let back: RunRecord = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back.cause, Some(refusal_cause()));
    }

    #[test]
    fn legacy_records_round_trip_without_codename_keys() {
        let legacy = r#"{"step_id":"s","index":0,"item":1,"run_id":"run_X","transcript_path":"/t","output":"","success":true,"finished_at":"2026-09-29T00:00:00Z"}"#;
        let cp: UnitCheckpoint = serde_json::from_str(legacy).unwrap();
        assert!(cp.codename.is_none());
        assert_eq!(serde_json::to_string(&cp).unwrap(), legacy);
    }

    #[test]
    fn codename_survives_step_result_conversion() {
        let item = crate::runner::ItemResult {
            index: 0,
            item: serde_json::json!(1),
            sub_id: "0".into(),
            rendered_prompt: String::new(),
            run_id: "run_U".into(),
            transcript_path: "/t".into(),
            output: String::new(),
            success: true,
            is_fixer: false,
            codename: Some("jade-reef/heron#1".into()),
            cause: None,
            error: None,
        };
        let rec = ItemResultRecord::from(&item);
        assert_eq!(rec.codename.as_deref(), Some("jade-reef/heron#1"));
        assert_eq!(
            crate::runner::ItemResult::from(&rec).codename,
            item.codename
        );
    }

    // ── known transcripts (live usage ledger discovery) ─────────────────

    #[test]
    fn known_transcripts_unions_step_results_events_and_dispatch_subruns() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let rec = sample_record("run_known");
        store.create(rec.clone(), "name: wf\nsteps: []\n").unwrap();
        let t = tmp.path().join("transcripts");
        // 1) a completed step with one fan-out item
        let mut sr = sample_step_result("assess");
        sr.transcript_path = t.join("run_STEP.jsonl");
        sr.items = vec![ItemResultRecord {
            codename: None,
            index: 0,
            item: serde_json::json!("a"),
            sub_id: "assess.0".into(),
            rendered_prompt: "p".into(),
            run_id: "run_ITEM1".into(),
            transcript_path: t.join("run_ITEM1.jsonl"),
            output: "o".into(),
            success: true,
            is_fixer: false,
            cause: None,
            error: None,
        }];
        store.append_step_result(&rec.id, &sr).unwrap();
        // 2) events: an in-flight unit (retry attempt) + a linear step working + a dispatch
        let ev = store.events_path(&rec.id);
        let lines = [
            serde_json::json!({"type":"unit_started","run_id":rec.id,"step_id":"assess","index":1,
                "unit_key":"b","agent":"a","transcript_path": t.join("run_RETRY.jsonl")}),
            serde_json::json!({"type":"step_working","run_id":rec.id,"step_id":"verify","note":null,
                "transcript_path": t.join("run_LIVE.jsonl")}),
            serde_json::json!({"type":"dispatch_started","run_id":rec.id,"sub_run_id":"sub_D1",
                "agent":"helper","transcript_path": store.sub_run_transcript_path("run_LIVE","sub_D1")}),
        ];
        std::fs::write(
            &ev,
            lines
                .iter()
                .map(|l| l.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        // 3) a grandchild only discoverable by walking sub/ of a known key
        let (sub2, _) = store.create_sub_run("sub_D1", "helper").unwrap();

        let got = store.known_transcripts(&rec.id);
        let keys: Vec<&str> = got.iter().map(|k| k.key.as_str()).collect();
        for want in [
            "run_STEP",
            "run_ITEM1",
            "run_RETRY",
            "run_LIVE",
            "sub_D1",
            sub2.as_str(),
        ] {
            assert!(keys.contains(&want), "missing {want} in {keys:?}");
        }
        assert_eq!(keys.len(), 6, "deduped: {keys:?}");
        let step_of = |k: &str| got.iter().find(|x| x.key == k).unwrap().step_id.clone();
        assert_eq!(step_of("run_RETRY").as_deref(), Some("assess"));
        assert_eq!(step_of("sub_D1"), None);
        // The grandchild's path is the nested layout under its real parent.
        let sub2_path = &got.iter().find(|x| x.key == sub2).unwrap().path;
        assert_eq!(*sub2_path, store.sub_run_transcript_path("sub_D1", &sub2));
    }

    #[test]
    fn known_transcripts_tolerates_garbage_and_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        assert!(store.known_transcripts("run_nope").is_empty());
        assert!(known_transcript_from_event_line("{not json").is_none());
        assert!(known_transcript_from_event_line(
            r#"{"type":"step_working","run_id":"r","step_id":"s","note":"tool"}"#
        )
        .is_none());
    }

    #[test]
    fn known_transcripts_first_occurrence_wins_step_results_before_events() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let rec = sample_record("run_dupe");
        store.create(rec.clone(), "name: wf\nsteps: []\n").unwrap();
        let t = tmp.path().join("transcripts");
        let mut sr = sample_step_result("real_label");
        sr.transcript_path = t.join("run_SAME.jsonl");
        store.append_step_result(&rec.id, &sr).unwrap();
        // The same transcript also shows up in the event stream under a
        // different (event-derived) step label, plus a garbage line.
        let ev_line = serde_json::json!({"type":"step_working","run_id":rec.id,
            "step_id":"event_label","note":null,"transcript_path": t.join("run_SAME.jsonl")});
        std::fs::write(
            store.events_path(&rec.id),
            format!("{{not json\n{ev_line}\n\n"),
        )
        .unwrap();

        let got = store.known_transcripts(&rec.id);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].key, "run_SAME");
        assert_eq!(got[0].step_id.as_deref(), Some("real_label"));
    }

    #[test]
    fn known_transcripts_finds_dispatch_children_of_a_step_agent_run() {
        // A workflow step's dispatch_agent child is created under the STEP
        // AGENT's run id (not the workflow run id), and only that step
        // agent's transcript key leads there.
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let rec = sample_record("run_wf");
        store.create(rec.clone(), "name: wf\nsteps: []\n").unwrap();
        let mut sr = sample_step_result("build");
        sr.transcript_path = tmp.path().join("transcripts/run_STEPAGENT.jsonl");
        store.append_step_result(&rec.id, &sr).unwrap();
        let (child, _) = store.create_sub_run("run_STEPAGENT", "helper").unwrap();
        let (grand, _) = store.create_sub_run(&child, "helper").unwrap();

        let got = store.known_transcripts(&rec.id);
        let keys: Vec<&str> = got.iter().map(|k| k.key.as_str()).collect();
        assert!(keys.contains(&child.as_str()), "{keys:?}");
        assert!(keys.contains(&grand.as_str()), "{keys:?}");
        assert_eq!(
            got.iter().find(|k| k.key == grand).unwrap().path,
            store.sub_run_transcript_path(&child, &grand)
        );
    }

    #[test]
    fn known_transcripts_from_step_result_line_names_step_and_items() {
        let mut sr = sample_step_result("s1");
        sr.transcript_path = PathBuf::from("/x/run_A.jsonl");
        sr.items = vec![ItemResultRecord {
            codename: None,
            index: 0,
            item: serde_json::json!(1),
            sub_id: "s1.0".into(),
            rendered_prompt: String::new(),
            run_id: "run_B".into(),
            transcript_path: PathBuf::from("/x/run_B.jsonl"),
            output: String::new(),
            success: true,
            is_fixer: false,
            cause: None,
            error: None,
        }];
        let line = serde_json::to_string(&sr).unwrap();
        let got = known_transcripts_from_step_result_line(&line);
        let pairs: Vec<(&str, Option<&str>)> = got
            .iter()
            .map(|k| (k.key.as_str(), k.step_id.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            vec![("run_A", Some("s1")), ("run_B", Some("s1"))],
            "{got:?}"
        );
        assert!(known_transcripts_from_step_result_line("{not json").is_empty());
    }

    #[test]
    fn known_transcripts_from_step_result_line_survives_a_newer_writers_shape() {
        // A newer writer: an unknown `kind`, fields this binary doesn't know,
        // and items missing fields this binary's record type requires. Usage
        // discovery needs only the ids and paths.
        let line = serde_json::json!({
            "step_id": "s9",
            "run_id": "run_WF",
            "transcript_path": "/x/run_C.jsonl",
            "kind": "quantum_fanout",
            "novel_field": {"nested": true},
            "items": [
                {"transcript_path": "/x/run_D.jsonl", "shiny": 1},
                {"index": 1},
                {"transcript_path": "/x/run_E.jsonl"}
            ]
        })
        .to_string();
        let got = known_transcripts_from_step_result_line(&line);
        let pairs: Vec<(&str, Option<&str>)> = got
            .iter()
            .map(|k| (k.key.as_str(), k.step_id.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("run_C", Some("s9")),
                ("run_D", Some("s9")),
                ("run_E", Some("s9"))
            ],
            "{got:?}"
        );
        // No step id: nothing to label the transcripts with.
        let anon = serde_json::json!({"transcript_path": "/x/run_F.jsonl"}).to_string();
        assert!(known_transcripts_from_step_result_line(&anon).is_empty());
    }

    #[test]
    fn known_transcripts_parsers_read_placement() {
        use crate::executor::Event;
        let line = |ev: &Event| serde_json::to_string(ev).unwrap();
        let unit = |host: Option<&str>| {
            line(&Event::UnitStarted {
                codename: None,
                run_id: "run_wf".into(),
                step_id: "fan".into(),
                index: 0,
                unit_key: "u0".into(),
                agent: Some("a".into()),
                transcript_path: PathBuf::from("/g/transcripts/run_U.jsonl"),
                host: host.map(str::to_string),
            })
        };
        let placed = known_transcript_from_event_line(&unit(Some("mini"))).unwrap();
        assert_eq!(placed.host.as_deref(), Some("mini"));
        assert_eq!(
            known_transcript_from_event_line(&unit(None)).unwrap().host,
            None
        );

        let started = |host: Option<&str>| {
            line(&Event::StepStarted {
                codename: None,
                run_id: "run_wf".into(),
                step_id: "build".into(),
                kind: StepKind::Linear,
                agent: Some("a".into()),
                host: host.map(str::to_string),
            })
        };
        assert_eq!(
            placed_step_from_event_line(&started(Some("mini"))),
            Some(("build".to_string(), "mini".to_string()))
        );
        assert_eq!(placed_step_from_event_line(&started(None)), None);
        assert_eq!(placed_step_from_event_line(&unit(Some("mini"))), None);
        assert_eq!(placed_step_from_event_line("{not json"), None);

        // A step result's host covers the step's transcript and every item
        // without a host of its own; an item's own host wins.
        let v = serde_json::json!({
            "step_id": "fan",
            "transcript_path": "/x/run_S.jsonl",
            "host": "mini",
            "items": [
                {"transcript_path": "/x/run_I0.jsonl"},
                {"transcript_path": "/x/run_I1.jsonl", "host": "kuki"}
            ]
        })
        .to_string();
        let got: Vec<(String, Option<String>)> = known_transcripts_from_step_result_line(&v)
            .into_iter()
            .map(|k| (k.key, k.host))
            .collect();
        assert_eq!(
            got,
            vec![
                ("run_S".to_string(), Some("mini".to_string())),
                ("run_I0".to_string(), Some("mini".to_string())),
                ("run_I1".to_string(), Some("kuki".to_string())),
            ]
        );
    }

    #[test]
    fn known_transcripts_carry_placement_across_sightings_and_step_started() {
        use crate::executor::Event;
        let tmp = tempfile::tempdir().unwrap();
        let store = RunStore::new(tmp.path().join("runs"));
        let rec = sample_record("run_placed");
        store.create(rec.clone(), "name: wf\nsteps: []\n").unwrap();
        let t = tmp.path().join("transcripts");
        // A fan-out step's result names a unit without a host...
        let mut sr = sample_step_result("fan");
        sr.transcript_path = t.join("run_FANSTEP.jsonl");
        sr.items = vec![ItemResultRecord {
            codename: None,
            index: 0,
            item: serde_json::json!("a"),
            sub_id: "fan.0".into(),
            rendered_prompt: String::new(),
            run_id: "run_UNIT".into(),
            transcript_path: t.join("run_UNIT.jsonl"),
            output: String::new(),
            success: true,
            is_fixer: false,
            cause: None,
            error: None,
        }];
        store.append_step_result(&rec.id, &sr).unwrap();
        let events = [
            // ...whose `unit_started` says where it ran.
            Event::UnitStarted {
                codename: None,
                run_id: rec.id.clone(),
                step_id: "fan".into(),
                index: 0,
                unit_key: "a".into(),
                agent: Some("a".into()),
                transcript_path: t.join("run_UNIT.jsonl"),
                host: Some("mini".into()),
            },
            // A placed linear step: host on `step_started` only.
            Event::StepStarted {
                codename: None,
                run_id: rec.id.clone(),
                step_id: "build".into(),
                kind: StepKind::Linear,
                agent: Some("a".into()),
                host: Some("kuki".into()),
            },
            Event::StepWorking {
                run_id: rec.id.clone(),
                step_id: "build".into(),
                note: None,
                transcript_path: Some(t.join("run_BUILD.jsonl")),
            },
            // A local linear step.
            Event::StepWorking {
                run_id: rec.id.clone(),
                step_id: "local".into(),
                note: None,
                transcript_path: Some(t.join("run_LOCAL.jsonl")),
            },
        ];
        let body: String = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap() + "\n")
            .collect();
        std::fs::write(store.events_path(&rec.id), body).unwrap();

        let got = store.known_transcripts(&rec.id);
        let host_of = |k: &str| {
            got.iter()
                .find(|x| x.key == k)
                .unwrap_or_else(|| panic!("{k} missing: {got:?}"))
                .host
                .clone()
        };
        assert_eq!(host_of("run_UNIT").as_deref(), Some("mini"));
        assert_eq!(host_of("run_BUILD").as_deref(), Some("kuki"));
        assert_eq!(host_of("run_FANSTEP"), None);
        assert_eq!(host_of("run_LOCAL"), None);
        // The durable step-results label still wins.
        let unit = got.iter().find(|x| x.key == "run_UNIT").unwrap();
        assert_eq!(unit.step_id.as_deref(), Some("fan"));
    }

    #[cfg(unix)]
    fn managed_parked_fixture(
        status: RunStatus,
    ) -> (TempDir, RunStore, rupu_runtime::managed_work::OwnerStamp) {
        let tmp = TempDir::new().unwrap();
        let global = tmp.path().canonicalize().unwrap();
        let store = RunStore::new(global.join("runs"));
        let mut record = sample_record("run_managed_parked");
        record.status = status;
        record.runner_pid = None;
        record.resume_requested_at = Some(Utc::now());
        store.create(record, SAMPLE_YAML).unwrap();
        let context = rupu_runtime::managed_work::Context::activate(
            &global,
            "55555555-5555-4555-8555-555555555555",
        )
        .unwrap();
        let mut guard = context.begin("workflow_run", "run_managed_parked").unwrap();
        guard
            .record_storage_root("execution", &store.run_dir("run_managed_parked"))
            .unwrap();
        let owner = guard.stamp().clone();
        guard.terminal("completed").unwrap();
        drop(guard);
        rupu_runtime::managed_execution::write_owner(
            &store.run_dir("run_managed_parked"),
            Some(&owner),
        )
        .unwrap();
        (tmp, store, owner)
    }

    #[test]
    #[cfg(unix)]
    fn managed_execution_readback_is_exact_read_only_and_refuses_resumed_work() {
        let (tmp, store, owner) = managed_parked_fixture(RunStatus::AwaitingApproval);
        let path = store.run_dir(&owner.target).join("run.json");
        let before = std::fs::read(&path).unwrap();
        let status = store
            .managed_execution_status(tmp.path(), &owner.target, &owner)
            .unwrap();
        assert_eq!(status.status, RunStatus::AwaitingApproval);
        assert!(status.owner_matches);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let mut record = store.load(&owner.target).unwrap();
        record.status = RunStatus::Running;
        store.update(&record).unwrap();
        assert!(store
            .managed_execution_status(tmp.path(), &owner.target, &owner)
            .is_err());
        record.status = RunStatus::Paused;
        record.runner_pid = Some(std::process::id());
        store.update(&record).unwrap();
        assert!(store
            .managed_execution_status(tmp.path(), &owner.target, &owner)
            .is_err());
        record.runner_pid = None;
        store.update(&record).unwrap();
        let lease =
            rupu_runtime::managed_execution::ExecutionLease::claim(&store.root, &owner.target)
                .unwrap();
        assert!(store
            .managed_execution_status(tmp.path(), &owner.target, &owner)
            .is_err());
        drop(lease);
        rupu_runtime::managed_execution::write_owner(&store.run_dir(&owner.target), None).unwrap();
        assert!(store
            .managed_execution_status(tmp.path(), &owner.target, &owner)
            .is_err());
    }

    #[test]
    #[cfg(unix)]
    fn managed_parked_cancel_is_exact_signal_free_and_idempotent() {
        for status in [RunStatus::Paused, RunStatus::AwaitingApproval] {
            let (tmp, store, owner) = managed_parked_fixture(status);
            let result = store
                .cancel_managed_parked(tmp.path(), &owner.target, &owner, Utc::now())
                .unwrap();
            assert_eq!(result, ManagedParkedCancelOutcome::Cancelled);
            let after = store.load(&owner.target).unwrap();
            assert_eq!(after.status, RunStatus::Cancelled);
            assert!(after.resume_requested_at.is_none());
            assert!(after.runner_pid.is_none());
            assert_eq!(
                store
                    .cancel_managed_parked(tmp.path(), &owner.target, &owner, Utc::now())
                    .unwrap(),
                ManagedParkedCancelOutcome::AlreadyCancelled
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn managed_parked_cancel_refuses_live_or_replaced_execution() {
        let (tmp, store, owner) = managed_parked_fixture(RunStatus::Paused);
        let mut record = store.load(&owner.target).unwrap();
        record.runner_pid = Some(std::process::id());
        store.update(&record).unwrap();
        assert!(store
            .cancel_managed_parked(tmp.path(), &owner.target, &owner, Utc::now())
            .is_err());
        assert_eq!(store.load(&owner.target).unwrap().status, RunStatus::Paused);
        record.runner_pid = None;
        store.update(&record).unwrap();
        rupu_runtime::managed_execution::write_owner(&store.run_dir(&owner.target), None).unwrap();
        assert!(store
            .cancel_managed_parked(tmp.path(), &owner.target, &owner, Utc::now())
            .is_err());
        assert_eq!(store.load(&owner.target).unwrap().status, RunStatus::Paused);
    }

    #[test]
    #[cfg(unix)]
    fn managed_parked_cancel_and_external_resume_share_one_atomic_precondition() {
        for _ in 0..8 {
            let (tmp, store, owner) = managed_parked_fixture(RunStatus::Paused);
            let start = std::sync::Arc::new(std::sync::Barrier::new(3));
            let cancel_store = RunStore::new(store.root.clone());
            let global = tmp.path().to_path_buf();
            let cancel_owner = owner.clone();
            let cancel_start = start.clone();
            let cancel = std::thread::spawn(move || {
                cancel_start.wait();
                cancel_store.cancel_managed_parked(
                    &global,
                    &cancel_owner.target,
                    &cancel_owner,
                    Utc::now(),
                )
            });
            let resume_store = RunStore::new(store.root.clone());
            let target = owner.target.clone();
            let resume_start = start.clone();
            let resume = std::thread::spawn(move || {
                resume_start.wait();
                resume_store.modify_if_status(&target, RunStatus::Paused, |record| {
                    record.status = RunStatus::Running;
                    record.runner_pid = Some(std::process::id());
                })
            });
            start.wait();
            let cancelled = cancel.join().unwrap().is_ok();
            let resumed = resume.join().unwrap().unwrap().is_ok();
            assert_ne!(
                cancelled, resumed,
                "cancel and stale resume cannot both win"
            );
            assert_eq!(
                store.load(&owner.target).unwrap().status,
                if cancelled {
                    RunStatus::Cancelled
                } else {
                    RunStatus::Running
                }
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn runner_claim_does_not_continue_when_another_process_holds_run_lock() {
        let (_tmp, store, owner) = managed_parked_fixture(RunStatus::Paused);
        let held = store.require_run_json_lock(&owner.target).unwrap();
        assert!(store.claim_runner(&owner.target).is_err());
        assert_eq!(store.load(&owner.target).unwrap().status, RunStatus::Paused);
        drop(held);
    }
}

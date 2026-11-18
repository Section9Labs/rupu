//! `FleetUnitDispatcher` — dispatches remote fan-out units through the
//! [`rupu_cp::host::registry::HostRegistry`], polling the mirrored run until
//! a terminal status is reached.

#![deny(clippy::all)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use rupu_agent::RunError;
use rupu_cp::{
    agent_launcher::AgentLaunchRequest,
    host::{
        connector::{
            decode_delta, encode_delta, encode_payload, HostConnector, HostConnectorError,
            RunStartEvidence,
        },
        registry::HostRegistry,
        skill_ship::{ShipOutcome, SkillBundle},
    },
};
use rupu_orchestrator::runner::{
    PreparedWorkspace, UnitCoverage, UnitDispatch, UnitDispatcher, UnitFailure, UnitOutcome,
    WorkspaceConflict, WorkspaceDelta,
};
use rupu_skills::{ship::SkillBundleManifest, SkillReason};

// ── Poll constants ─────────────────────────────────────────────────────────────

/// How long a placed run may take before the coordinator stops waiting.
///
/// This is a WALL-CLOCK budget, not a poll count. It replaces a
/// `POLL_MAX_ATTEMPTS: u32 = 120` that, at a flat 500 ms interval, gave a
/// placed run 60 SECONDS total to reach a terminal status.
///
/// Sixty seconds cannot accommodate a placed run doing real work. Measured on
/// a live host: an enumeration agent started at 20:21:33 and finished
/// `completed` at 20:23:16 — 103 s. The coordinator abandoned it at 60 s,
/// reported the step failed, and DISCARDED its workspace delta. The run had
/// succeeded; only the result was thrown away.
///
/// Four hours is chosen to be longer than the work, not to be a guess at it.
/// An offensive campaign step, a long build, or an agent that pages through a
/// large surface all legitimately run for minutes to hours; a bound below the
/// work turns a healthy run into a false failure, which is the same defect at
/// the other end of the run as the startup race this loop already handles.
const POLL_MAX_WALL: std::time::Duration = std::time::Duration::from_secs(4 * 60 * 60);

/// How long a placed run may take to show ANY sign of having started before
/// the coordinator stops waiting.
///
/// [`POLL_MAX_WALL`] is the right budget for a run that is demonstrably
/// alive, and the wrong budget for a run that never started. The two are
/// different failures and this loop must not conflate them:
///
/// * started — the host shows the run doing work. Four hours.
/// * never-started — the host shows no trace of it. The launch was accepted
///   but the remote process died before doing anything, so no amount of
///   further waiting will help and every minute of it holds a fan-out
///   semaphore slot.
///
/// **This deadline must never key on `get_run`.** It originally did, and that
/// was wrong: a standalone `rupu run <agent>` writes `run.json` only after
/// the agent has FINISHED (`cmd/run.rs` awaits the agent task, then "Write
/// run.json so the run is observable via RunStore"), so a placed agent run is
/// invisible to `get_run` for its entire duration. Keying a five-minute
/// deadline on that signal abandoned healthy runs: measured in production, an
/// `ariadne-network-pathfinder` unit was killed off at five minutes with its
/// process alive, its scanner running and 184 result lines already written.
/// The condition below is [`HostConnector::run_start_evidence`] instead —
/// true within seconds of the remote `rupu` starting, and false when it never
/// did.
///
/// Measured in production: a remote agent died in `launch_agent`'s detached
/// process with `save worker record: io rename …: No such file or directory`
/// and never wrote `run.json`. The coordinator polled it for over 90 minutes
/// and would have gone to four hours — and because the fan-out step had
/// `max_parallel: 2`, two such units held both semaphore slots and the whole
/// workflow stopped making progress while still looking healthy.
///
/// Five minutes is chosen against the real startup cost, not as a guess:
/// staging a ~50 MB workspace over SSH has been measured at ~60 s on this
/// fleet, and the remote process start (config read, provider resolution,
/// run registration) is seconds on top. Five minutes is ~5× that, so a
/// genuinely slow launch still wins; it is also ~48× shorter than the wall
/// budget, so a launch that never happened surfaces while an operator is
/// still looking at the run rather than after it has blocked a fan-out for
/// half a working day. Anything much below ~3 minutes would start racing
/// large-workspace staging again — the exact #645 regression — and anything
/// much above ~10 minutes stops being a fast failure.
const POLL_MAX_STARTUP: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How often the poll loop asks the host whether the run has started, while
/// it has neither observed the run nor seen evidence of a start.
///
/// The probe is an extra round trip, so it is throttled rather than run on
/// every 500 ms poll — but it must run REPEATEDLY, not once at the deadline:
/// a single probe at one instant would turn a transient ssh failure into a
/// falsely-blamed launch, which is the same class of bug as the deadline it
/// guards. Ten probes over the startup window is negligible traffic next to
/// the poll loop itself, and once the evidence latches (or `get_run`
/// succeeds) it stops entirely — a run that starts promptly, the common
/// case, never probes at all.
const STARTUP_EVIDENCE_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Poll interval for the first [`POLL_FAST_ATTEMPTS`] polls.
///
/// Kept tight so a short run — the common case for a probe or a precondition
/// step — still returns promptly.
const POLL_INTERVAL_FAST: std::time::Duration = std::time::Duration::from_millis(500);
/// Poll interval after the fast phase.
///
/// A four-hour budget at 500 ms would be ~28,800 ssh invocations per placed
/// unit. Backing off to 5 s keeps a long run's cost proportionate (~2,880) and
/// leaves the host's ssh capacity for the units actually doing work — this
/// codebase has already tripped a lasting connection block by hammering a host.
const POLL_INTERVAL_SLOW: std::time::Duration = std::time::Duration::from_secs(5);
/// Number of polls served at [`POLL_INTERVAL_FAST`] before backing off. 60 ×
/// 500 ms = the first 30 s, which covers launch, workspace staging and startup.
const POLL_FAST_ATTEMPTS: u32 = 60;

/// The interval to wait before poll number `attempt`.
fn poll_interval_for(attempt: u32) -> std::time::Duration {
    if attempt < POLL_FAST_ATTEMPTS {
        POLL_INTERVAL_FAST
    } else {
        POLL_INTERVAL_SLOW
    }
}
// Why a `get_run` failure is NOT believed until the run has been seen once.
//
// `launch_agent` returns as soon as the DETACHED remote command has been
// spawned — `(setsid <argv> </dev/null >/dev/null 2>>…/launch.log &)` — so the
// run record on the host is created asynchronously, after the remote `rupu`
// has started, read its config and registered the run. Until that lands, `get_run` legitimately
// answers "unknown run", and "the host does not know this run" is
// indistinguishable from "the host has not started it yet".
//
// That window is not a constant we can pick: a step with `workspace: sync`
// stages the workspace before the remote `rupu` starts, so it scales with the
// workspace. Measured — a placed step from a small scratch project registered
// before the first poll and passed, while the SAME step from a 57 MB project
// lost the race every time and was reported FAILED even though it went on to
// complete on the host.
//
// So a pre-observation error retries for the whole poll budget instead. See the
// `observed` flag in the poll loop below.

// ── Helpers ───────────────────────────────────────────────────────────────────

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "rejected")
}

fn host_err_to_run_err(e: HostConnectorError) -> RunError {
    RunError::Provider(e.to_string())
}

/// What a unit whose skills shipped launches with: the manifest, and the
/// step's skill entries as they resolved on the coordinator (`layer:name`),
/// so a host whose own layers would read a bare name or `*` differently —
/// a bare name it holds in both layers is ambiguous there — runs exactly
/// the shipped set.
struct ShippedSkills {
    manifest: SkillBundleManifest,
    skills: Vec<String>,
    preload_skills: Vec<String>,
}

impl ShippedSkills {
    fn new(manifest: SkillBundleManifest, step: Option<&rupu_skills::ResolvedSkills>) -> Self {
        let (mut skills, mut preload_skills) = (Vec::new(), Vec::new());
        for g in step.map(|s| s.entries()).unwrap_or_default() {
            let entry = format!("{}:{}", g.skill.layer, g.name());
            if g.preload {
                preload_skills.push(entry);
            } else {
                skills.push(entry);
            }
        }
        Self {
            manifest,
            skills,
            preload_skills,
        }
    }
}

/// How every P5 downgrade warning ends, whichever transport said why.
const DOWNGRADE: &str = "; the unit uses that host's installed skills";

/// `msg` led by `host <id>: `, unless it already is. A connector may name
/// its peer another way (HTTP by its base URL), so every placed-unit failure
/// names the host id the workflow placed it on.
fn prefix_host(host: &str, msg: &str) -> String {
    let prefix = format!("host {host}: ");
    if msg.starts_with(&prefix) {
        msg.to_string()
    } else {
        format!("{prefix}{msg}")
    }
}

/// Why a read taken before the unit was seen terminal can be short: the unit
/// may still be writing its stream on the host.
const SNAPSHOT_REASON: &str =
    "so it was read while the unit may still have been running on the host";

/// Why a terminal read the transport could not confirm whole can be short.
const UNCONFIRMED_REASON: &str =
    "the host's final copy of the stream did not arrive, so this is what was mirrored while the \
     unit ran";

/// The unit's coverage stream, or why it could not be collected.
///
/// `snapshot` names why this read was taken before the unit was seen terminal
/// (a poll error after the run was observed, the wall timeout): the stream is
/// then [`UnitCoverage::Partial`] whatever the transport says, since the unit
/// may still be writing it. A terminal read is `Partial` too when the
/// transport cannot confirm it holds the whole stream
/// ([`rupu_cp::host::connector::CoverageRead::complete`]). The reasons never
/// name the host — the runner's warning does.
async fn collect_coverage(
    conn: &Arc<dyn HostConnector>,
    run_id: &str,
    snapshot: Option<&str>,
) -> UnitCoverage {
    match conn.unit_coverage(run_id).await {
        Ok(read) => match snapshot {
            Some(why) => UnitCoverage::Partial {
                bytes: read.bytes,
                reason: format!("{why}, {SNAPSHOT_REASON}"),
            },
            None if read.complete => UnitCoverage::Stream(read.bytes),
            None => UnitCoverage::Partial {
                bytes: read.bytes,
                reason: UNCONFIRMED_REASON.to_string(),
            },
        },
        Err(e) => UnitCoverage::Unavailable(e.to_string()),
    }
}

/// Collect a unit's netflow (spec 2026-10-14 §N3) and say what is missing:
/// `None` when nothing needs saying. The connector lands the stream, or says
/// its mirror does (`ByMirror`) or that nothing needs landing (`NotNeeded`,
/// local); the landing record under `runs_root` then says what arrived.
/// `terminal` is false for a snapshot read (a poll error after the run was
/// observed, the wall timeout). The message never names the host:
/// `prefix_host` adds it, as for every placed-unit warning.
async fn collect_netflow(
    conn: &Arc<dyn HostConnector>,
    run_id: &str,
    terminal: bool,
    runs_root: &Path,
) -> Option<String> {
    use rupu_cp::host::connector::NetflowLanding;
    use rupu_netflow::land::{read_landing_record, LandingStatus};
    let landing = match conn.land_run_netflow(run_id, terminal, runs_root).await {
        Ok(l) => l,
        Err(e) => return Some(format!("netflow from this unit was not collected: {e}")),
    };
    if landing == NetflowLanding::NotNeeded {
        return None;
    }
    let (root, id) = (runs_root.to_path_buf(), run_id.to_string());
    let record = tokio::task::spawn_blocking(move || read_landing_record(&root, &id))
        .await
        .ok()
        .flatten();
    match record {
        None => Some(if terminal {
            "netflow from this unit was not collected yet".to_string()
        } else {
            "netflow from this unit was not collected yet: the unit had not finished when the \
             coordinator stopped waiting"
                .to_string()
        }),
        Some(r) => match r.status {
            LandingStatus::Complete => None,
            LandingStatus::Partial => Some(format!(
                "netflow from this unit may be incomplete: {}",
                r.reason.unwrap_or_default()
            )),
            LandingStatus::Unavailable => Some(format!(
                "netflow from this unit was not collected: {}",
                r.reason.unwrap_or_default()
            )),
        },
    }
}

/// Why a unit that never ran on its host has no netflow.
const NEVER_STARTED_REASON: &str = "the unit never started on the host";

/// Record that a placed unit never ran on `host`, so its netflow roster line
/// does not read "not collected yet" forever (spec 2026-10-14 §N3): no run
/// means no stream and no mirror to land one, and the runner named the unit
/// in the roster before dispatch. An `unavailable` record with the reason.
/// Should the host turn out to have run it after all, a later mirror landing
/// still wins: a record is never downgraded, and `unavailable` → `complete`
/// is an upgrade. Best-effort: a failure is logged.
async fn record_never_started(runs_root: &Path, run_id: &str, host: &str) {
    let (root, id, host) = (
        runs_root.to_path_buf(),
        run_id.to_string(),
        host.to_string(),
    );
    let written = tokio::task::spawn_blocking(move || {
        rupu_netflow::land::land_and_record(
            &root,
            &id,
            &host,
            None,
            false,
            Some(NEVER_STARTED_REASON.to_string()),
        )
    })
    .await;
    match written {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::warn!(run_id, error = %e, "could not record that the unit never started")
        }
        Err(e) => {
            tracing::warn!(run_id, error = %e, "could not record that the unit never started")
        }
    }
}

// ── Workspace-delta bridge ──────────────────────────────────────────────────
//
// The orchestrator's `WorkspaceDelta` is opaque: `payload` is whatever the
// dispatcher chooses, and `changed`/`deleted` are mirrored for observability.
// We define the bridge here so the orchestrator never sees the codec types.
// The chosen payload encoding IS the connector wire encoding (`encode_delta` /
// `decode_delta`), so the same self-describing bytes flow coordinator→host and
// host→coordinator without a second format.

/// Convert a codec [`rupu_workspace::Delta`] into the orchestrator's opaque
/// [`WorkspaceDelta`]: mirror `changed`/`deleted` for logging, and stash the
/// wire-encoded delta as the opaque `payload`.
fn to_orchestrator_delta(d: &rupu_workspace::Delta) -> WorkspaceDelta {
    WorkspaceDelta {
        changed: d.changed.clone(),
        deleted: d.deleted.clone(),
        payload: encode_delta(d),
    }
}

/// Decode an orchestrator [`WorkspaceDelta`] back into a codec
/// [`rupu_workspace::Delta`] for `apply_deltas`.
fn from_orchestrator_delta(
    wd: &WorkspaceDelta,
) -> Result<rupu_workspace::Delta, HostConnectorError> {
    decode_delta(&wd.payload)
}

// ── Resolver — production vs. test seam ───────────────────────────────────────

/// Internal enum so tests can inject a fixed connector without a registry.
enum Resolver {
    Registry(Arc<HostRegistry>),
    Fixed(Arc<dyn HostConnector>),
}

impl Resolver {
    fn resolve(&self, host: &str) -> Result<Arc<dyn HostConnector>, RunError> {
        match self {
            Resolver::Registry(reg) => reg
                .resolve(host)
                .map_err(|e| RunError::Provider(e.to_string())),
            Resolver::Fixed(conn) => Ok(Arc::clone(conn)),
        }
    }
}

/// Lifetime of a supported local coordinator, not its independently admitted
/// executor. Explicitly destroy the inner future before closing this receipt;
/// cancellation never marks a launched child terminal.
struct LocalDispatchLifetime<F: std::future::Future> {
    inner: Option<std::pin::Pin<Box<F>>>,
    owner: Option<(
        rupu_runtime::managed_work::Context,
        rupu_runtime::managed_work::OwnerStamp,
    )>,
}

impl<F: std::future::Future> LocalDispatchLifetime<F> {
    fn new(
        future: F,
        owner: Option<(
            rupu_runtime::managed_work::Context,
            rupu_runtime::managed_work::OwnerStamp,
        )>,
    ) -> Self {
        Self {
            inner: Some(Box::pin(future)),
            owner,
        }
    }
}

impl<F: std::future::Future> std::future::Future for LocalDispatchLifetime<F> {
    type Output = F::Output;
    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.get_mut()
            .inner
            .as_mut()
            .expect("coordinator future polled after drop")
            .as_mut()
            .poll(cx)
    }
}

impl<F: std::future::Future> Drop for LocalDispatchLifetime<F> {
    fn drop(&mut self) {
        drop(self.inner.take());
        if let Some((context, owner)) = self.owner.take() {
            if let Err(error) = context.finish(&owner, "execution_returned") {
                tracing::warn!(%error, "local dispatch coordinator outcome could not be persisted");
            }
        }
    }
}

// ── FleetUnitDispatcher ───────────────────────────────────────────────────────

/// Dispatches remote fan-out units through the [`HostRegistry`].
///
/// Production path: `new(registry, global, project)` — resolves the
/// connector from the registry on every `dispatch_unit` call.
/// Test/seam path: `from_connector(conn, global, project)` — bypasses
/// registry resolution.
pub struct FleetUnitDispatcher {
    resolver: Resolver,
    /// The CP global dir: `NodeMirror` mirrors a placed unit's transcript to
    /// `<global>/transcripts/<run_id>.jsonl` (PR #646), which is what
    /// `unit_transcript_path` hands the runner. Also the global layer a
    /// unit's agent and skills are resolved in before they are shipped.
    global: PathBuf,
    /// The workflow's project root, whose `.rupu/` is the project layer a
    /// unit's agent and skills are resolved in.
    project: Option<PathBuf>,
    /// The coordinator's run store root (`<global>/runs`), where a unit's
    /// netflow landing record is read (spec 2026-10-14 §N3). Defaults to
    /// `<global>/runs`; `with_runs_root` sets the store's actual root.
    runs_root: PathBuf,
}

impl FleetUnitDispatcher {
    /// Production constructor: resolves the connector via `registry` per call.
    pub fn new(registry: Arc<HostRegistry>, global: PathBuf, project: Option<PathBuf>) -> Self {
        Self {
            resolver: Resolver::Registry(registry),
            runs_root: global.join("runs"),
            global,
            project,
        }
    }

    /// Read netflow landing records under `runs_root` (the coordinator
    /// `RunStore`'s root) instead of the default `<global>/runs`.
    pub fn with_runs_root(mut self, runs_root: PathBuf) -> Self {
        self.runs_root = runs_root;
        self
    }

    /// Seam constructor for tests: always uses `conn`, skipping registry lookup.
    pub fn from_connector(
        conn: Arc<dyn HostConnector>,
        global: PathBuf,
        project: Option<PathBuf>,
    ) -> Self {
        Self {
            resolver: Resolver::Fixed(conn),
            runs_root: global.join("runs"),
            global,
            project,
        }
    }

    /// P1: resolve on the coordinator what the unit is granted — its agent's
    /// keys, when this coordinator has the agent, plus the step's — and ship
    /// those skills to the host. What the unit launches with, or `None` when
    /// nothing ships or the host can't take shipped skills (P5: a warning,
    /// and the host's installed copies). Fails, before anything is staged or
    /// launched, when a skill doesn't resolve here, as a local run would, or
    /// the transfer fails.
    async fn ship_unit_skills(
        &self,
        conn: &Arc<dyn HostConnector>,
        unit: &UnitDispatch,
        warnings: &mut Vec<String>,
    ) -> Result<Option<ShippedSkills>, RunError> {
        let project = self.project.as_ref().map(|root| root.join(".rupu"));
        let mut requests = Vec::with_capacity(2);
        if let Some(agent) = self.coordinator_agent(&unit.agent, warnings).await {
            requests.push((
                SkillReason::Agent,
                agent.skills.unwrap_or_default(),
                agent.preload_skills.unwrap_or_default(),
            ));
        }
        requests.push((
            SkillReason::Launch,
            unit.skills.clone(),
            unit.preload_skills.clone(),
        ));
        let dirs = rupu_skills::LayerDirs::for_layers(&self.global, project.as_deref());
        let (dirs, agent) = (&dirs, unit.agent.as_str());
        let resolve = move |requests| async move {
            rupu_runtime::assembly::resolve_skill_requests(dirs, agent, requests)
                .await
                .map_err(|e| RunError::Provider(e.to_string()))
        };
        let Some(resolved) = resolve(requests).await? else {
            return Ok(None);
        };
        let bundle = SkillBundle::new(
            resolved
                .entries()
                .iter()
                .map(|g| Arc::clone(&g.skill))
                .collect(),
        );
        match conn
            .ship_skills(&bundle)
            .await
            .map_err(host_err_to_run_err)?
        {
            ShipOutcome::Shipped(manifest) => {
                // The step's own set, alone: the union above keeps the first
                // request's reason and ORs preload across requests.
                let step = resolve(vec![(
                    SkillReason::Launch,
                    unit.skills.clone(),
                    unit.preload_skills.clone(),
                )])
                .await?;
                Ok(Some(ShippedSkills::new(manifest, step.as_deref())))
            }
            ShipOutcome::NotNeeded => Ok(None),
            ShipOutcome::Unsupported(why) => {
                warnings.push(format!("{why}{DOWNGRADE}"));
                Ok(None)
            }
        }
    }

    /// This coordinator's copy of `name`, whose skill keys ship with the unit.
    /// `None` when it has none (the step's skills still ship); when its own
    /// file can't be read, also a warning naming it, since the agent's skills
    /// then come from the host's installed copies. Another agent's broken
    /// file changes nothing.
    async fn coordinator_agent(
        &self,
        name: &str,
        warnings: &mut Vec<String>,
    ) -> Option<rupu_agent::AgentSpec> {
        let found = rupu_agent::fd_budget::retry_on_fd_exhaustion(
            name,
            &rupu_agent::fd_budget::Policy::default(),
            rupu_agent::fd_budget::grow,
            || {
                let global = self.global.clone();
                let project = self.project.as_ref().map(|root| root.join(".rupu"));
                let name = name.to_string();
                async move {
                    tokio::task::spawn_blocking(move || {
                        rupu_agent::find_agent_tolerant(&global, project.as_deref(), &name)
                    })
                    .await
                    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
                }
            },
        )
        .await;
        match found {
            Ok(agent) => Some(agent),
            Err(rupu_agent::AgentLoadError::NotFound(_)) => None,
            Err(e) => {
                warnings.push(format!(
                    "the coordinator could not read agent `{name}` ({e}), so its skills are not \
                     shipped; the host's installed copies are used for them"
                ));
                None
            }
        }
    }

    /// Launch the unit (staging its workspace first when it syncs one) and
    /// poll the mirrored run until it is terminal.
    async fn launch_and_wait(
        &self,
        conn: &Arc<dyn HostConnector>,
        unit: UnitDispatch,
        host: &str,
        skill_bundle: Option<SkillBundleManifest>,
    ) -> Result<UnitOutcome, UnitFailure> {
        let unit_run_id = unit.run_id.clone();

        // When the unit runs in `Sync` mode, stage the step's ALREADY-PACKED
        // workspace on the host BEFORE launching, so the agent runs against
        // the staged tree. The payload is shared with every other unit in the
        // step; the staged directory the host hands back is this unit's alone.
        // `None` ⇒ self-contained: byte-for-byte the prior path.
        let working_dir = match &unit.workspace {
            Some(ws) => {
                let dir = conn
                    .stage_workspace(ws.to_vec())
                    .await
                    .map_err(host_err_to_run_err)?;
                Some(dir)
            }
            None => None,
        };

        // Launch the agent run on the remote host (against the staged dir, when
        // workspace sync is active).
        let run_id = match conn
            .launch_agent(AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                codename: unit.codename.clone(),
                agent: unit.agent,
                prompt: Some(unit.rendered_prompt),
                // The run's mode, rendered as `--mode` by every connector, so
                // the host's own `permission_mode` default never applies.
                mode: unit.mode.map(|m| m.as_str().to_string()),
                target: None,
                working_dir: working_dir.clone(),
                run_id: Some(unit_run_id.clone()),
                // Every connector delivers this or refuses the launch.
                findings_profile: unit.findings_profile,
                // Likewise: delivered as `--engagement-profile`, or refused.
                engagement_profiles: unit.engagement_profiles,
                // Likewise: delivered as `--skill` / `--preload-skill`, or
                // refused.
                skills: unit.skills,
                preload_skills: unit.preload_skills,
                // What `ship_skills` confirmed the host holds; `None` when
                // nothing ships or the host can't take shipped skills (P5).
                skill_bundle,
                // Delivered as `--no-messaging` / `--messaging-tool`, or
                // refused.
                messaging: (&unit.messaging).into(),
            })
            .await
        {
            Ok(id) => id,
            Err(e) => {
                // Staging succeeded but the launch never happened, so
                // `collect_workspace_delta` will never run for this unit —
                // discard the remote scratch now or it leaks forever.
                // Best-effort: the launch error is what the caller sees.
                if let Some(dir) = &working_dir {
                    if let Err(discard_err) = conn.discard_workspace(dir).await {
                        tracing::warn!(
                            host,
                            dir,
                            error = %discard_err,
                            "best-effort workspace discard failed after launch_agent error"
                        );
                    }
                }
                return Err(host_err_to_run_err(e).into());
            }
        };

        // Poll the mirrored run until a terminal status is reached.
        //
        // `observed` gates how a poll ERROR is treated. Before the first
        // successful read the run may simply not exist yet — the launch is
        // detached, so registration is asynchronous — and we retry. Once the
        // run has been read even once the host demonstrably knows it, so any
        // later error is real and propagates immediately, exactly as before.
        //
        // WHICH deadline governs is selected by `started` — evidence that the
        // remote process actually began work — NOT by `observed`.
        //
        // This distinction is the whole fix. `observed` cannot bound a
        // startup, because for a placed AGENT run it only ever becomes true
        // at the very END: `rupu run <agent>` writes `run.json` after the
        // agent task completes, so "never observed" is the normal state of a
        // healthy placed run for its entire life. A startup deadline keyed on
        // it killed live units at five minutes. `started` is asked of the
        // host directly (`run_start_evidence`) and is true within seconds of
        // the remote `rupu` starting.
        //
        // Both flags only ever LENGTHEN the budget: once either flips true
        // the wall budget applies and is never shortened again.
        let mut observed = false;
        let mut started_evidence = false;
        let mut last_evidence: Option<RunStartEvidence> = None;
        let mut last_startup_err: Option<String> = None;
        let started = tokio::time::Instant::now();
        let deadline = started + POLL_MAX_WALL;
        let startup_deadline = started + POLL_MAX_STARTUP;
        // First evidence probe is one interval in, not at t=0: a run that has
        // only just been launched has nothing to show yet, and the common
        // case completes before the first probe is ever due.
        let mut last_probe = started;
        let mut attempt: u32 = 0;
        while tokio::time::Instant::now()
            < if observed || started_evidence {
                deadline
            } else {
                startup_deadline
            }
        {
            if attempt > 0 {
                tokio::time::sleep(poll_interval_for(attempt)).await;
            }
            attempt = attempt.saturating_add(1);

            // Ask the host whether the run started, while that is still the
            // question. Throttled, and skipped entirely once either flag is
            // set, so this costs nothing on the happy path.
            if !observed
                && !started_evidence
                && last_probe.elapsed() >= STARTUP_EVIDENCE_PROBE_INTERVAL
            {
                last_probe = tokio::time::Instant::now();
                let evidence = conn.run_start_evidence(&run_id).await;
                last_evidence = Some(evidence);
                if evidence == RunStartEvidence::Started {
                    started_evidence = true;
                    tracing::debug!(
                        run_id = %run_id,
                        host,
                        "placed run is not observable through get_run yet, but the \
                         host shows it started; the wall budget governs from here"
                    );
                }
            }

            let rec = match conn.get_run(&run_id).await {
                Ok(rec) => {
                    observed = true;
                    rec
                }
                Err(e) if !observed => {
                    last_startup_err = Some(e.to_string());
                    tracing::debug!(
                        run_id = %run_id,
                        attempt,
                        error = %last_startup_err.as_deref().unwrap_or(""),
                        "placed run not registered on the host yet; retrying"
                    );
                    continue;
                }
                Err(e) => {
                    // A best-effort snapshot, unlike the terminal arm below:
                    // the poll just failed after the run was seen, so the
                    // unit may well still be running on the host, and no
                    // `await_run_mirror` is done here. Whatever it writes to
                    // its coverage stream after this read is not collected,
                    // so the stream is Partial and the runner says so.
                    let why = format!("the coordinator's poll of the run failed ({e})");
                    let coverage = collect_coverage(conn, &run_id, Some(&why)).await;
                    // Likewise a snapshot for its netflow: what lands later is
                    // the mirror's business, and the record says so.
                    let warnings = collect_netflow(conn, &run_id, false, &self.runs_root)
                        .await
                        .into_iter()
                        .collect();
                    return Err(UnitFailure {
                        warnings,
                        error: host_err_to_run_err(e),
                        coverage,
                    });
                }
            };

            // All HostConnector::get_run impls return the query_run_detail
            // envelope: {"run": <RunRecord>, "steps": [...], "usage": {...}}.
            // Read from the nested "run" object, not the top-level envelope.
            let run = &rec["run"];
            let status = run["status"].as_str().unwrap_or("").to_string();

            if is_terminal_status(&status) {
                // The host says terminal, but the coordinator-side mirror
                // (SSH's tail pump is a spawned task) may still be mid-flight
                // on its terminal work — final transcript catch-up above all.
                // This process is `rupu workflow run`: it exits the moment
                // the workflow completes, and a spawned task dies with it.
                // Join the mirror BEFORE reporting the unit terminal, or the
                // mirrored transcript is silently truncated at whatever the
                // tail happened to deliver (measured on a real host: the
                // closing assistant_message / turn_end / run_complete lines
                // lost). No-op for transports that don't mirror this way.
                conn.await_run_mirror(&run_id).await;

                // The unit's coverage stream, on every terminal outcome: a
                // failed unit's findings are still real. Collected before the
                // delta so a delta error below still carries it. Partial when
                // the transport cannot confirm the copy is whole.
                let coverage = collect_coverage(conn, &run_id, None).await;
                // And its netflow (spec 2026-10-14 §N3), after the mirror was
                // joined: a mirroring transport lands from that mirror. A gap
                // is a warning on whichever outcome follows, never a failure.
                let warnings: Vec<String> = collect_netflow(conn, &run_id, true, &self.runs_root)
                    .await
                    .into_iter()
                    .collect();

                let output = run["final_output"].as_str().unwrap_or("").to_string();
                let success = status == "completed";
                let error = (!success).then(|| {
                    run["error_message"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| status.clone())
                });

                // Collect the workspace delta when staging was active. On a
                // successful unit, surface collect/decode failures (losing the
                // delta would silently drop the unit's work). On a failed unit,
                // still collect best-effort so the host scratch is cleaned up,
                // but carry no delta.
                let workspace_delta = match (&working_dir, success) {
                    (Some(dir), true) => {
                        let bytes = match conn.collect_workspace_delta(dir).await {
                            Ok(b) => b,
                            Err(e) => {
                                return Err(UnitFailure {
                                    warnings,
                                    error: host_err_to_run_err(e),
                                    coverage,
                                })
                            }
                        };
                        let delta = match decode_delta(&bytes) {
                            Ok(d) => d,
                            Err(e) => {
                                return Err(UnitFailure {
                                    warnings,
                                    error: host_err_to_run_err(e),
                                    coverage,
                                })
                            }
                        };
                        Some(to_orchestrator_delta(&delta))
                    }
                    (Some(dir), false) => {
                        let _ = conn.collect_workspace_delta(dir).await;
                        None
                    }
                    (None, _) => None,
                };

                return Ok(UnitOutcome {
                    warnings,
                    output,
                    success,
                    error,
                    workspace_delta,
                    coverage,
                });
            }
        }

        // The poll loop exhausted its attempts without seeing a terminal
        // status, so `collect_workspace_delta` above never ran for this unit
        // either — discard the remote scratch here for the same reason as the
        // `launch_agent` error arm above.
        if let Some(dir) = &working_dir {
            if let Err(discard_err) = conn.discard_workspace(dir).await {
                tracing::warn!(
                    host,
                    dir,
                    error = %discard_err,
                    "best-effort workspace discard failed after poll timeout"
                );
            }
        }

        // Which deadline actually fired decides what this error is allowed to
        // claim. Only the startup arm may say the run never started; a wall
        // timeout on a run the host said WAS running must not.
        let never_started = !observed && !started_evidence;

        // A run the host never showed has no stream to collect — and saying
        // "no coverage stream" on top of "never started" would mislead.
        //
        // Otherwise this read is a best-effort snapshot, not a final one: on a
        // wall timeout the unit may still be running on the host (we only gave
        // up watching), and no `await_run_mirror` is done here, so lines it
        // writes to its coverage stream after this read are not collected —
        // a Partial stream, which the runner merges and warns about.
        let coverage = if never_started {
            UnitCoverage::NotLaunched
        } else {
            collect_coverage(
                conn,
                &run_id,
                Some("the coordinator stopped waiting at its wall-clock budget"),
            )
            .await
        };
        // Its netflow by the same rule: a snapshot landing for a run the host
        // showed, nothing for one it never did.
        let warnings = if never_started {
            Vec::new()
        } else {
            collect_netflow(conn, &run_id, false, &self.runs_root)
                .await
                .into_iter()
                .collect()
        };

        Err(UnitFailure {
            warnings,
            error: RunError::Provider(match (never_started, last_startup_err) {
                // Never started: the run was launched but the host never showed
                // any sign of it. Say that, rather than "timed out polling" — the
                // distinction is the difference between "still running, we gave
                // up watching" and "it never started", and the connector's own
                // message for this case blames `rupu run show` support. Then ask
                // the connector what the remote process itself said: a launch
                // that dies instantly (wrong cwd, missing agent, bad flag,
                // unresolvable provider) explains itself on stderr, and the
                // connector may have kept that. Without it, this error is the
                // ONLY trace the failure leaves — measured: hours spent on a
                // "does not support `rupu run show`" that was a dead process.
                (true, Some(err)) => {
                    let mut msg = format!(
                        "remote unit run {run_id} never registered on host {host}: \
                     gave up after {attempt} polls over {}s (the startup \
                     deadline, not the {}h run budget) WITHOUT EVER OBSERVING \
                     THE RUN. The launch was accepted but the host never \
                     reported the run even once, so the remote process almost \
                     certainly died before registering it — check that host's \
                     launch log for this run. Last poll error: {err}",
                        POLL_MAX_STARTUP.as_secs(),
                        POLL_MAX_WALL.as_secs() / 3600,
                    );
                    // Say what the host itself answered about the run starting —
                    // and, when it could not answer, say THAT rather than let the
                    // sentence above read as a confirmed dead launch.
                    msg.push_str(match last_evidence {
                        Some(RunStartEvidence::NoTrace) => {
                            " The host was also asked directly and reported no \
                         trace of this run (no transcript, no run artifacts, \
                         no live process carrying its id)."
                        }
                        Some(RunStartEvidence::Started) | None => "",
                        Some(RunStartEvidence::Unknown) => {
                            " The host could not answer whether the run started, \
                         so this may be a transport failure rather than a \
                         dead launch."
                        }
                    });
                    if let Some(diag) = conn.launch_diagnostics(&run_id).await {
                        msg.push_str(&format!(
                            "\nremote launch stderr (host {host}, run {run_id}):\n{diag}"
                        ));
                    }
                    msg
                }
                (true, None) => format!(
                    "remote unit run {run_id} on host {host} showed no sign of \
                 starting within {}s and was abandoned after {attempt} polls",
                    POLL_MAX_STARTUP.as_secs()
                ),
                // The run started (the host said so, or answered `get_run` at
                // least once) and then outlived the wall budget.
                (false, _) => format!(
                    "timed out waiting for remote unit run {run_id} on host {host} \
                 after {attempt} polls over {}s; the run may STILL BE RUNNING \
                 on the host — its work is not lost, only unobserved from here",
                    POLL_MAX_WALL.as_secs()
                ),
            }),
            coverage,
        })
    }
}

#[async_trait]
impl UnitDispatcher for FleetUnitDispatcher {
    fn records_managed_dispatch(&self) -> bool {
        true
    }
    /// Pack the coordinator workspace once for a whole step.
    ///
    /// Two things are load-bearing here and neither was true when this pack
    /// lived inside `dispatch_unit`:
    ///
    /// 1. **It runs once per step, not once per unit.** The caller
    ///    (`run_fanout_step` / `dispatch_placed_step`) owns the "one logical
    ///    moment" all of a step's units stage from, so it owns the pack.
    /// 2. **It runs on the blocking pool.** `rupu_workspace::pack` is a fully
    ///    synchronous tree walk + tar/git pack — measured at ~64 s for a
    ///    51 MB / 3,345-file workspace. Awaiting nothing while occupying a
    ///    runtime worker thread for a minute starves the poll loops and the
    ///    SSH tail pumps that keep every OTHER in-flight unit alive, so with
    ///    P concurrent packs P worker threads went dark at once. The CLI is
    ///    `#[tokio::main]` multi-thread; `spawn_blocking` is where this
    ///    belongs.
    async fn prepare_workspace(
        &self,
        workspace_path: &Path,
    ) -> Result<PreparedWorkspace, RunError> {
        let ws = workspace_path.to_path_buf();
        let payload = tokio::task::spawn_blocking(move || rupu_workspace::pack(&ws))
            .await
            .map_err(|e| RunError::Provider(format!("workspace pack task failed: {e}")))?
            .map_err(|e| RunError::Provider(e.to_string()))?;
        Ok(PreparedWorkspace::new(encode_payload(&payload)))
    }

    /// Ships the unit's skills, then launches it and waits for it. Every
    /// failure after `host` resolves, and the error of a remote run that
    /// failed, names the host ([`prefix_host`]); so does each warning.
    async fn dispatch_unit(
        &self,
        unit: UnitDispatch,
        host: &str,
    ) -> Result<UnitOutcome, UnitFailure> {
        let unit_run_id = unit.run_id.clone();
        let mut warnings = Vec::new();
        let mut unit = unit;
        let result = match self.resolver.resolve(host) {
            Ok(conn) => {
                // Bind the ownership decision to this exact resolved Arc.
                // A host name can alias Local, so names never establish the
                // external-service exclusion from managed local shutdown.
                let external = conn.managed_execution_is_external();
                let tracked_local = !external && conn.managed_local_execution_is_independent();
                let managed =
                    match rupu_runtime::managed_work::Context::current().map_err(|error| {
                        RunError::Preflight(format!("managed dispatch admission: {error}"))
                    })? {
                        Some(context) => {
                            let mut guard = context
                                .begin(
                                    if external {
                                        "remote_unit"
                                    } else if tracked_local {
                                        "local_dispatch"
                                    } else {
                                        "placed_unit"
                                    },
                                    &format!("{host}/{}", unit.run_id),
                                )
                                .map_err(|error| {
                                    RunError::Preflight(format!(
                                        "managed dispatch admission: {error}"
                                    ))
                                })?;
                            guard.set_running(None).map_err(|error| {
                                RunError::Preflight(format!("managed dispatch admission: {error}"))
                            })?;
                            let owner = guard.stamp().clone();
                            let child = guard.context();
                            drop(guard);
                            Some((context, owner, child))
                        }
                        None => None,
                    };
                let local_context = if external {
                    None
                } else {
                    managed.as_ref().map(|(_, _, child)| child.clone())
                };
                let mirror_context = if external {
                    managed.as_ref().map(|(_, _, child)| child.clone())
                } else {
                    None
                };
                let lifetime_owner = managed
                    .as_ref()
                    .filter(|_| tracked_local)
                    .map(|(context, owner, _)| (context.clone(), owner.clone()));
                let result = LocalDispatchLifetime::new(
                    rupu_cp::node::mirror::with_remote_mirror_context(
                        mirror_context,
                        rupu_runtime::managed_work::scope(local_context, async {
                            match self.ship_unit_skills(&conn, &unit, &mut warnings).await {
                                Ok(Some(shipped)) => {
                                    unit.skills = shipped.skills;
                                    unit.preload_skills = shipped.preload_skills;
                                    self.launch_and_wait(&conn, unit, host, Some(shipped.manifest))
                                        .await
                                }
                                Ok(None) => self.launch_and_wait(&conn, unit, host, None).await,
                                Err(error) => Err(error.into()),
                            }
                        }),
                    ),
                    lifetime_owner,
                )
                .await;
                if let Some((context, owner, _)) = managed.filter(|_| !tracked_local) {
                    let (coverage, outcome) = match &result {
                        Ok(result) => (
                            &result.coverage,
                            if result.success {
                                "completed"
                            } else {
                                "failed"
                            },
                        ),
                        Err(error) => (&error.coverage, "failed"),
                    };
                    if matches!(
                        coverage,
                        UnitCoverage::Stream(_) | UnitCoverage::NotLaunched
                    ) {
                        if let Err(error) = context.finish(&owner, outcome) {
                            tracing::warn!(%error, "managed placed-unit terminal observation could not be persisted");
                        }
                    }
                }
                result
            }
            Err(e) => Err(e.into()),
        };
        // A unit that never ran on its host (`NotLaunched`: an unknown host,
        // a refused skill shipment, a staging or launch error, a run the
        // host never showed) has no stream for `collect_netflow` to land.
        // Say so where the read side looks. A local unit has no roster line
        // and its ledgers are already here.
        if host != "local" && matches!(&result, Err(f) if f.coverage == UnitCoverage::NotLaunched) {
            record_never_started(&self.runs_root, &unit_run_id, host).await;
        }
        // Every warning names the host: the ones built here (skills) and the
        // ones `launch_and_wait` collected (netflow). `prefix_host` is
        // idempotent, so one already named is left alone.
        let prefixed =
            |ws: Vec<String>| -> Vec<String> { ws.iter().map(|w| prefix_host(host, w)).collect() };
        let warnings = prefixed(warnings);
        match result {
            Ok(mut outcome) => {
                outcome.error = outcome.error.map(|e| prefix_host(host, &e));
                outcome.warnings = prefixed(std::mem::take(&mut outcome.warnings));
                outcome.warnings.extend(warnings);
                Ok(outcome)
            }
            Err(mut failure) => {
                if let RunError::Provider(m) = &failure.error {
                    failure.error = RunError::Provider(prefix_host(host, m));
                }
                failure.warnings = prefixed(std::mem::take(&mut failure.warnings));
                failure.warnings.extend(warnings);
                Err(failure)
            }
        }
    }

    /// Bridge the orchestrator's opaque deltas to the `rupu-workspace` codec and
    /// apply them to the coordinator workspace. Conflicts (overlapping tar files
    /// or conflicting git hunks) become [`WorkspaceConflict`]; any other codec
    /// failure is surfaced as a conflict-class step failure too.
    ///
    /// A delta's finding-tag log is never written as a file: once the files
    /// apply, its events are merged into the log under the deltas' root by id
    /// (`Delta::take_tag_log`, `rupu_coverage::merge_tag_log_copies`), so tag
    /// changes made here while the unit ran survive, and units that all
    /// tagged don't conflict. A failed merge is a warning, never a failed
    /// apply, as every other coverage-ingest problem is.
    async fn apply_workspace_deltas(
        &self,
        workspace_path: &Path,
        deltas: &[WorkspaceDelta],
    ) -> Result<(), WorkspaceConflict> {
        let mut codec = Vec::with_capacity(deltas.len());
        let mut tag_logs = Vec::new();
        for wd in deltas {
            let delta =
                from_orchestrator_delta(wd).map_err(|e| WorkspaceConflict(vec![e.to_string()]))?;
            let (rest, tag_log) = delta
                .take_tag_log()
                .map_err(|e| WorkspaceConflict(vec![e.to_string()]))?;
            codec.push(rest);
            tag_logs.extend(tag_log);
        }
        match rupu_workspace::apply_deltas(workspace_path, &codec) {
            Ok(()) => {}
            Err(rupu_workspace::SyncError::Conflict(paths)) => {
                return Err(WorkspaceConflict(paths))
            }
            Err(e) => return Err(WorkspaceConflict(vec![e.to_string()])),
        }
        if let Some(first) = codec.first().filter(|_| !tag_logs.is_empty()) {
            let merged = rupu_workspace::delta_root(workspace_path, first.mode)
                .map_err(|e| e.to_string())
                .and_then(|root| {
                    rupu_coverage::merge_tag_log_copies(
                        &rupu_coverage::TagLog::for_workspace(&root),
                        &tag_logs,
                    )
                    .map_err(|e| e.to_string())
                });
            match merged {
                Ok(m) if m.unreadable > 0 => tracing::warn!(
                    unreadable = m.unreadable,
                    appended = m.appended,
                    "skipped finding-tag log lines in a unit's workspace delta that this rupu version cannot read"
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    error = %e,
                    copies = tag_logs.len(),
                    "could not merge the units' finding-tag logs into the coordinator's; their tag changes are not applied"
                ),
            }
        }
        Ok(())
    }

    /// Decode the unit's delta, drop its `.rupu/coverage/`
    /// (`rupu_workspace::Delta::without_coverage`) and re-encode it. On the
    /// blocking pool: a git patch is parsed and re-printed, a tar archive
    /// re-packed, and either can be large.
    async fn strip_delta_coverage(&self, delta: &WorkspaceDelta) -> Result<WorkspaceDelta, String> {
        let codec = from_orchestrator_delta(delta).map_err(|e| e.to_string())?;
        let stripped = tokio::task::spawn_blocking(move || codec.without_coverage())
            .await
            .map_err(|e| format!("coverage strip task failed: {e}"))?
            .map_err(|e| e.to_string())?;
        Ok(to_orchestrator_delta(&stripped))
    }

    /// The path is only truthful when the host mirrors the unit's run here
    /// AND will actually EXECUTE it under `unit_run_id` — otherwise the
    /// mirror lands at the id the connector minted for itself (or there is no
    /// mirror at all) and this path names a file that never exists.
    fn unit_transcript_path(&self, host: &str, unit_run_id: &str) -> Option<PathBuf> {
        let conn = self.resolver.resolve(host).ok()?;
        // The path is the coordinator's MIRROR of the unit's transcript: a
        // local or HTTP unit honours the id but has no mirror here.
        if !(conn.serves_runs_from_local_mirror() && conn.honours_supplied_run_id()) {
            return None;
        }
        Some(rupu_cp::host::transcript_paths::agent_mirror_path(
            &self.global,
            unit_run_id,
        ))
    }
}

// ── Registry builder ──────────────────────────────────────────────────────────

/// What a `host: local` unit launches through: a detached `rupu run` of this
/// binary (`cp serve`'s own launcher). Without one the local connector
/// refused every placed unit with "no agent launcher configured". `None`
/// (logged) only when this binary can't locate itself, and then a `host:
/// local` unit fails with that refusal.
fn local_agent_launcher() -> Option<Arc<dyn rupu_cp::agent_launcher::AgentLauncher>> {
    match std::env::current_exe() {
        Ok(exe) => Some(Arc::new(
            crate::cp_agent_launcher::SubprocessAgentLauncher { exe },
        )),
        Err(e) => {
            tracing::warn!(error = %e, "cannot locate the rupu binary; `host: local` units cannot launch");
            None
        }
    }
}

/// Build a `FleetUnitDispatcher` only when the workflow needs one.
///
/// Returns `None` when the workflow has no `distribute:` or `host:` step
/// (fast path — avoids constructing the registry).  When a dispatcher is
/// returned, it is wired to `run_store` so mirrored unit runs appear in the
/// same store the coordinator reads.
pub fn build_dispatcher_if_needed(
    workflow: &rupu_orchestrator::Workflow,
    global: &Path,
    project_root: Option<&Path>,
    run_store: Arc<rupu_orchestrator::runs::RunStore>,
    pricing: rupu_config::PricingConfig,
) -> Option<Arc<dyn UnitDispatcher>> {
    if !workflow
        .steps
        .iter()
        .any(|s| s.distribute.is_some() || s.host.is_some())
    {
        return None;
    }

    let runs_root = run_store.root.clone();
    let node_registry = Arc::new(rupu_cp::node::NodeRegistry::new());
    let node_mirror = Arc::new(rupu_cp::node::NodeMirror::new(Arc::clone(&run_store)));
    let local = rupu_cp::host::local::LocalHostConnector::new(
        None,
        local_agent_launcher(),
        None,
        None,
        Arc::clone(&run_store),
        global.to_path_buf(),
    )
    .with_pricing(pricing.clone());
    let host_store = rupu_workspace::HostStore {
        root: global.join("hosts"),
    };
    let registry = HostRegistry::new(host_store, Arc::new(local)).with_tunnel_deps(
        node_registry,
        node_mirror,
        run_store,
        Arc::new(rupu_cp::customers::CustomerPricing::new(
            global.to_path_buf(),
            pricing,
        )),
    );

    Some(Arc::new(
        FleetUnitDispatcher::new(
            Arc::new(registry),
            global.to_path_buf(),
            project_root.map(Path::to_path_buf),
        )
        .with_runs_root(runs_root),
    ))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    use rupu_cp::{
        host::connector::{
            EventByteStream, HostConnector, HostConnectorError, HostInfo, RunListQuery,
            RunStartEvidence,
        },
        launcher::LaunchRequest,
        session_sender::SendMessageRequest,
        session_starter::SessionStartRequest,
    };

    // ── Fake connector — success path ─────────────────────────────────────────

    struct FakeConnector {
        tracked_local: bool,
        pause_before_admission: bool,
        pause_after_admission: bool,
        external: bool,
        launch_context: std::sync::Mutex<Option<rupu_runtime::managed_work::OwnerStamp>>,
        run_id: &'static str,
        get_run_response: serde_json::Value,
        /// How many `get_run` calls fail with `Unsupported` before the run
        /// "registers". Models the real ssh connector: `launch_agent` returns
        /// once the DETACHED remote command is spawned, so the run record does
        /// not exist until the remote `rupu` has actually started.
        get_run_failures_before_ready: std::sync::atomic::AtomicU32,
        /// What `launch_diagnostics` answers — the remote process's captured
        /// stderr. `None` models a transport that keeps none (the trait
        /// default) or a launch that wrote nothing.
        launch_stderr: Option<&'static str>,
        /// Ordered log of the connector calls the dispatcher made.
        calls: std::sync::Mutex<Vec<&'static str>>,
        /// How many polls report `running` before the run goes terminal.
        /// Models a placed run doing real work — the case the old fixed
        /// 120-poll budget could not express.
        non_terminal_polls: std::sync::atomic::AtomicU32,
        /// What `run_start_evidence` answers. The default is `NoTrace` — a
        /// connector that CAN look and found nothing — because that is the
        /// dead-launch case the startup deadline exists for; `Unknown` (the
        /// trait default, a transport with no probe) is exercised
        /// explicitly by its own test.
        start_evidence: RunStartEvidence,
        /// The most recent `launch_agent` request, so tests can assert what
        /// the dispatcher forwarded (the unit's minted id, its profile).
        launched: std::sync::Mutex<Option<AgentLaunchRequest>>,
        /// What `unit_coverage` answers: the unit's coverage stream.
        coverage: Vec<u8>,
        /// When set, `unit_coverage` fails as an unreachable host would.
        coverage_fails: bool,
        /// When set, `unit_coverage` says the transport could not confirm the
        /// bytes are the whole stream (SSH whose final pull did not land).
        coverage_incomplete: bool,
        /// What `collect_workspace_delta` returns. `None` models a host that
        /// cannot be reached when the coordinator asks for the delta.
        delta: Option<Vec<u8>>,
        /// When set, `get_run` fails once the `non_terminal_polls` have been
        /// served — a host that stops answering after the run was observed.
        poll_error_after_running: bool,
        /// What `ship_skills` answers.
        ship: ShipScript,
        /// The skill names of every bundle `ship_skills` was handed, sorted.
        shipped: std::sync::Mutex<Vec<Vec<String>>>,
        /// When set, `launch_agent` fails as an unreachable host would.
        launch_error: Option<&'static str>,
        /// What `land_run_netflow` answers; `None` ⇒ `NotNeeded` (local).
        netflow: Option<rupu_cp::host::connector::NetflowLanding>,
        /// The landing record `land_run_netflow` writes before it answers,
        /// standing in for the transport's mirror having landed the stream.
        netflow_record: Option<rupu_netflow::land::LandingRecord>,
        /// When set, `land_run_netflow` fails as an unreachable host would.
        netflow_fails: bool,
        /// The `terminal` flag of every `land_run_netflow` call, in order.
        netflow_calls: std::sync::Mutex<Vec<bool>>,
    }

    /// What a fake's `ship_skills` answers.
    #[derive(Clone)]
    enum ShipScript {
        Answer(rupu_cp::host::skill_ship::ShipOutcome),
        Unreachable(&'static str),
        Unsupported(&'static str),
    }

    impl FakeConnector {
        fn completed() -> Self {
            Self {
                tracked_local: false,
                pause_before_admission: false,
                pause_after_admission: false,
                external: false,
                launch_context: Default::default(),
                run_id: "run_x",
                // Real envelope shape: {"run": <RunRecord>, "steps": [...], "usage": {...}}
                get_run_response: serde_json::json!({
                    "run": {
                        "status": "completed",
                        "final_output": "fake-out"
                    }
                }),
                get_run_failures_before_ready: std::sync::atomic::AtomicU32::new(0),
                launch_stderr: None,
                calls: Default::default(),
                non_terminal_polls: std::sync::atomic::AtomicU32::new(0),
                start_evidence: RunStartEvidence::NoTrace,
                launched: Default::default(),
                coverage: Vec::new(),
                coverage_fails: false,
                coverage_incomplete: false,
                delta: None,
                poll_error_after_running: false,
                ship: ShipScript::Answer(rupu_cp::host::skill_ship::ShipOutcome::NotNeeded),
                shipped: Default::default(),
                launch_error: None,
                netflow: None,
                netflow_record: None,
                netflow_fails: false,
                netflow_calls: Default::default(),
            }
        }

        /// A run that is not registered on the host for its first `n` polls —
        /// the workspace-sync case, where staging delays the remote start.
        fn completed_after_startup_delay(n: u32) -> Self {
            let mut c = Self::completed();
            c.get_run_failures_before_ready = std::sync::atomic::AtomicU32::new(n);
            c
        }

        /// A run that stays non-terminal for `n` polls before completing —
        /// a placed run doing real work for longer than the old fixed budget.
        fn completed_after_non_terminal_polls(n: u32) -> Self {
            let mut c = Self::completed();
            c.non_terminal_polls = std::sync::atomic::AtomicU32::new(n);
            c
        }

        fn failed() -> Self {
            Self {
                tracked_local: false,
                pause_before_admission: false,
                pause_after_admission: false,
                external: false,
                launch_context: Default::default(),
                run_id: "run_y",
                get_run_response: serde_json::json!({
                    "run": {
                        "status": "failed",
                        "error_message": "boom"
                    }
                }),
                get_run_failures_before_ready: std::sync::atomic::AtomicU32::new(0),
                launch_stderr: None,
                calls: Default::default(),
                non_terminal_polls: std::sync::atomic::AtomicU32::new(0),
                start_evidence: RunStartEvidence::NoTrace,
                launched: Default::default(),
                coverage: Vec::new(),
                coverage_fails: false,
                coverage_incomplete: false,
                delta: None,
                poll_error_after_running: false,
                ship: ShipScript::Answer(rupu_cp::host::skill_ship::ShipOutcome::NotNeeded),
                shipped: Default::default(),
                launch_error: None,
                netflow: None,
                netflow_record: None,
                netflow_fails: false,
                netflow_calls: Default::default(),
            }
        }

        /// THE production shape this module got wrong: a placed agent run
        /// that is ALIVE and working, but which `get_run` cannot see for `n`
        /// polls because `rupu run <agent>` does not write `run.json` until
        /// the agent finishes. The host, asked directly, says it started.
        fn alive_but_unobservable_for(n: u32) -> Self {
            let mut c = Self::completed_after_startup_delay(n);
            c.start_evidence = RunStartEvidence::Started;
            c
        }

        /// A transport with no start probe at all — the `HostConnector`
        /// default. Nothing can clear the startup deadline for it.
        fn with_unknown_evidence(n: u32) -> Self {
            let mut c = Self::completed_after_startup_delay(n);
            c.start_evidence = RunStartEvidence::Unknown;
            c
        }
    }

    #[async_trait]
    impl HostConnector for FakeConnector {
        fn managed_local_execution_is_independent(&self) -> bool {
            self.tracked_local
        }
        fn managed_execution_is_external(&self) -> bool {
            self.external
        }
        async fn ship_skills(
            &self,
            bundle: &rupu_cp::host::skill_ship::SkillBundle,
        ) -> Result<
            rupu_cp::host::skill_ship::ShipOutcome,
            rupu_cp::host::connector::HostConnectorError,
        > {
            self.calls.lock().unwrap().push("ship_skills");
            let mut names: Vec<String> =
                bundle.skills().iter().map(|s| s.name.to_string()).collect();
            names.sort();
            self.shipped.lock().unwrap().push(names);
            match &self.ship {
                ShipScript::Answer(a) => Ok(a.clone()),
                ShipScript::Unreachable(m) => Err(HostConnectorError::Unreachable(m.to_string())),
                ShipScript::Unsupported(m) => Err(HostConnectorError::Unsupported(m.to_string())),
            }
        }

        async fn info(&self) -> Result<HostInfo, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_run(&self, _req: LaunchRequest) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_agent(
            &self,
            req: AgentLaunchRequest,
        ) -> Result<String, HostConnectorError> {
            *self.launch_context.lock().unwrap() = rupu_runtime::managed_work::Context::current()
                .unwrap()
                .and_then(|context| context.owner_stamp().unwrap());
            self.calls.lock().unwrap().push("launch_agent");
            if self.pause_before_admission {
                std::future::pending::<()>().await;
            }
            if self.tracked_local {
                let context = rupu_runtime::managed_work::Context::current()
                    .unwrap()
                    .unwrap();
                let mut child = context
                    .begin("agent_process", req.run_id.as_deref().unwrap())
                    .unwrap();
                child.set_running(None).unwrap();
            }

            *self.launched.lock().unwrap() = Some(req);
            match self.launch_error {
                Some(m) => Err(HostConnectorError::Unreachable(m.to_string())),
                None => Ok(self.run_id.to_string()),
            }
        }
        async fn start_session(
            &self,
            _req: SessionStartRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn send_session_turn(
            &self,
            _req: SendMessageRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn list_runs(
            &self,
            _params: RunListQuery,
        ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
            unimplemented!()
        }
        async fn get_run(&self, _run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
            if self.pause_after_admission {
                std::future::pending::<()>().await;
            }

            use std::sync::atomic::Ordering;
            self.calls.lock().unwrap().push("get_run");
            if self.get_run_failures_before_ready.load(Ordering::SeqCst) > 0 {
                self.get_run_failures_before_ready
                    .fetch_sub(1, Ordering::SeqCst);
                // The exact shape the ssh connector produces for a run the
                // host does not know yet.
                return Err(HostConnectorError::Unsupported(
                    "remote host h1 does not support `rupu run show`: \
                     host unreachable: [error] unknown run: run_x"
                        .into(),
                ));
            }
            if self.non_terminal_polls.load(Ordering::SeqCst) > 0 {
                self.non_terminal_polls.fetch_sub(1, Ordering::SeqCst);
                return Ok(serde_json::json!({ "run": { "status": "running" } }));
            }
            if self.poll_error_after_running {
                return Err(HostConnectorError::Unreachable("host went away".into()));
            }
            Ok(self.get_run_response.clone())
        }
        async fn approve_run(&self, _run_id: &str, _mode: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn reject_run(
            &self,
            _run_id: &str,
            _reason: Option<&str>,
        ) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn cancel_run(&self, _run_id: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn await_run_mirror(&self, _run_id: &str) {
            self.calls.lock().unwrap().push("await_run_mirror");
        }
        async fn launch_diagnostics(&self, _run_id: &str) -> Option<String> {
            self.calls.lock().unwrap().push("launch_diagnostics");
            self.launch_stderr.map(str::to_string)
        }
        async fn run_start_evidence(&self, _run_id: &str) -> RunStartEvidence {
            self.calls.lock().unwrap().push("run_start_evidence");
            self.start_evidence
        }
        fn serves_runs_from_local_mirror(&self) -> bool {
            // Models the SSH connector: its runs are mirrored into the CP
            // global dir, so the dispatcher can hand the runner a transcript
            // path before the run even exists on disk.
            true
        }
        fn honours_supplied_run_id(&self) -> bool {
            // …and, also like SSH, it launches under the run id the caller
            // supplied (asserted by
            // `dispatch_unit_launches_under_the_coordinator_minted_run_id`),
            // which is what makes that announced path truthful.
            true
        }
        // `pause_run`/`resume_run` are intentionally NOT overridden on any
        // fake `HostConnector` in this module — the real fleet dispatch path
        // (`FleetUnitDispatcher`) only ever launches + polls + collects a
        // unit's output, never pausing/resuming a unit run, so every fake
        // here inherits `HostConnector`'s default `Unsupported` impl, same as
        // the unoverridden `stage_workspace`/`collect_workspace_delta` below
        // (see `fleet_pause_resume_are_unsupported_by_default`).
        async fn stream_run_events(
            &self,
            _run_id: &str,
        ) -> Result<EventByteStream, HostConnectorError> {
            unimplemented!()
        }
        async fn get_transcript(
            &self,
            _path: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn land_run_netflow(
            &self,
            run_id: &str,
            terminal: bool,
            runs_root: &std::path::Path,
        ) -> Result<rupu_cp::host::connector::NetflowLanding, HostConnectorError> {
            self.calls.lock().unwrap().push("land_run_netflow");
            self.netflow_calls.lock().unwrap().push(terminal);
            if self.netflow_fails {
                return Err(HostConnectorError::Unreachable("down".into()));
            }
            if let Some(record) = &self.netflow_record {
                let path = rupu_netflow::land::landing_record_path(runs_root, run_id);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, serde_json::to_vec(record).unwrap()).unwrap();
            }
            Ok(self
                .netflow
                .clone()
                .unwrap_or(rupu_cp::host::connector::NetflowLanding::NotNeeded))
        }
        async fn unit_coverage(
            &self,
            _run_id: &str,
        ) -> Result<rupu_cp::host::connector::CoverageRead, HostConnectorError> {
            self.calls.lock().unwrap().push("unit_coverage");
            if self.coverage_fails {
                return Err(HostConnectorError::Unreachable("down".into()));
            }
            Ok(rupu_cp::host::connector::CoverageRead {
                bytes: self.coverage.clone(),
                complete: !self.coverage_incomplete,
            })
        }
        async fn list_messages(
            &self,
            _id: &str,
            _q: rupu_runtime::services::operator::ViewQuery,
        ) -> Result<rupu_runtime::services::operator::MessagesView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn send_operator_message(
            &self,
            _id: &str,
            _msg: rupu_cp::host::connector::OperatorMessageRequest,
        ) -> Result<rupu_runtime::services::operator::OperatorSendReply, HostConnectorError>
        {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn run_board(
            &self,
            _id: &str,
        ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn pull_finding_artifact(
            &self,
            _sha256: &str,
            _dest: &std::path::Path,
            _max_bytes: u64,
        ) -> Result<(), HostConnectorError> {
            Err(HostConnectorError::Unsupported("test double".into()))
        }
        async fn stage_workspace(&self, _payload: Vec<u8>) -> Result<String, HostConnectorError> {
            Ok("/stage/w".to_string())
        }
        async fn collect_workspace_delta(
            &self,
            _working_dir: &str,
        ) -> Result<Vec<u8>, HostConnectorError> {
            match &self.delta {
                Some(bytes) => Ok(bytes.clone()),
                None => Err(HostConnectorError::Unreachable("host went away".into())),
            }
        }
        async fn proxy_get_json(
            &self,
            _path_and_query: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
    }

    // ── Fake connector — Unreachable on launch ────────────────────────────────

    struct UnreachableConnector;

    #[async_trait]
    impl HostConnector for UnreachableConnector {
        async fn ship_skills(
            &self,
            _: &rupu_cp::host::skill_ship::SkillBundle,
        ) -> Result<
            rupu_cp::host::skill_ship::ShipOutcome,
            rupu_cp::host::connector::HostConnectorError,
        > {
            Ok(rupu_cp::host::skill_ship::ShipOutcome::NotNeeded)
        }

        async fn info(&self) -> Result<HostInfo, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_run(&self, _req: LaunchRequest) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_agent(
            &self,
            _req: AgentLaunchRequest,
        ) -> Result<String, HostConnectorError> {
            Err(HostConnectorError::Unreachable("h1 is down".to_string()))
        }
        async fn start_session(
            &self,
            _req: SessionStartRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn send_session_turn(
            &self,
            _req: SendMessageRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn list_runs(
            &self,
            _params: RunListQuery,
        ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
            unimplemented!()
        }
        async fn get_run(&self, _run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn approve_run(&self, _run_id: &str, _mode: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn reject_run(
            &self,
            _run_id: &str,
            _reason: Option<&str>,
        ) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn cancel_run(&self, _run_id: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn stream_run_events(
            &self,
            _run_id: &str,
        ) -> Result<EventByteStream, HostConnectorError> {
            unimplemented!()
        }
        async fn get_transcript(
            &self,
            _path: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn land_run_netflow(
            &self,
            _run_id: &str,
            _terminal: bool,
            _runs_root: &std::path::Path,
        ) -> Result<rupu_cp::host::connector::NetflowLanding, HostConnectorError> {
            Ok(rupu_cp::host::connector::NetflowLanding::NotNeeded)
        }
        async fn unit_coverage(
            &self,
            _run_id: &str,
        ) -> Result<rupu_cp::host::connector::CoverageRead, HostConnectorError> {
            Ok(rupu_cp::host::connector::CoverageRead {
                bytes: Vec::new(),
                complete: true,
            })
        }
        async fn list_messages(
            &self,
            _id: &str,
            _q: rupu_runtime::services::operator::ViewQuery,
        ) -> Result<rupu_runtime::services::operator::MessagesView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn send_operator_message(
            &self,
            _id: &str,
            _msg: rupu_cp::host::connector::OperatorMessageRequest,
        ) -> Result<rupu_runtime::services::operator::OperatorSendReply, HostConnectorError>
        {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn run_board(
            &self,
            _id: &str,
        ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn pull_finding_artifact(
            &self,
            _sha256: &str,
            _dest: &std::path::Path,
            _max_bytes: u64,
        ) -> Result<(), HostConnectorError> {
            Err(HostConnectorError::Unsupported("test double".into()))
        }
        async fn proxy_get_json(
            &self,
            _path_and_query: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn make_unit() -> UnitDispatch {
        UnitDispatch {
            step_id: "s".to_string(),
            agent: "a".to_string(),
            rendered_prompt: "p".to_string(),
            index: 0,
            run_id: "r".to_string(),
            workspace: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            mode: None,
            messaging: Default::default(),
            codename: None,
        }
    }

    /// Pack a real directory through the dispatcher's OWN `prepare_workspace`.
    ///
    /// The pack no longer lives inside `dispatch_unit` — it happens once per
    /// step in the caller — so tests that want a genuinely packed workspace
    /// (real `rupu_workspace::pack` + real wire encoding) go through the seam
    /// where it now lives instead of inventing a fixture payload.
    async fn prepared_ws(d: &FleetUnitDispatcher, path: &Path) -> PreparedWorkspace {
        d.prepare_workspace(path)
            .await
            .expect("packing a real temp dir must succeed")
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    #[test]
    fn local_dispatch_receipt_closes_after_inner_future_is_destroyed() {
        use rupu_runtime::managed_work::{Context, IntentState, OwnerStamp};
        struct Inner {
            context: Context,
            owner: OwnerStamp,
            destroyed: Arc<std::sync::atomic::AtomicBool>,
        }
        impl std::future::Future for Inner {
            type Output = ();
            fn poll(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<()> {
                std::task::Poll::Pending
            }
        }
        impl Drop for Inner {
            fn drop(&mut self) {
                assert_eq!(
                    self.context
                        .intent_record(&self.owner.intent_id)
                        .unwrap()
                        .state,
                    IntentState::Running
                );
                self.destroyed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let mut guard = context.begin("local_dispatch", "local/run_child").unwrap();
        guard.set_running(None).unwrap();
        let owner = guard.stamp().clone();
        drop(guard);
        let destroyed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let future = LocalDispatchLifetime::new(
            Inner {
                context: context.clone(),
                owner: owner.clone(),
                destroyed: destroyed.clone(),
            },
            Some((context.clone(), owner.clone())),
        );
        drop(future);
        assert!(destroyed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            context.intent_record(&owner.intent_id).unwrap().state,
            IntentState::Terminal
        );
    }

    #[tokio::test]
    async fn dropping_tracked_local_dispatch_closes_only_its_coordinator() {
        use rupu_runtime::managed_work::{self, Context, IntentState};
        for before_admission in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let context =
                Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
            let mut fake = FakeConnector::completed();
            fake.tracked_local = true;
            fake.pause_before_admission = before_admission;
            fake.pause_after_admission = !before_admission;
            let conn = Arc::new(fake);
            let dispatcher =
                FleetUnitDispatcher::from_connector(conn.clone(), context.global_dir.clone(), None);
            let task = tokio::spawn(managed_work::scope(Some(context.clone()), async move {
                dispatcher.dispatch_unit(make_unit(), "local_alias").await
            }));
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    if before_admission {
                        if conn.calls.lock().unwrap().contains(&"launch_agent") {
                            break;
                        }
                    } else if context.find_owner("agent_process", "r").is_ok() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let owner = conn.launch_context.lock().unwrap().clone().unwrap();
            assert_eq!(owner.kind, "local_dispatch");
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            let receipt = context.intent_record(&owner.intent_id).unwrap();
            assert_eq!(receipt.state, IntentState::Terminal);
            assert_eq!(receipt.outcome.as_deref(), Some("execution_returned"));
            let snapshot = context.snapshot(20).unwrap();
            if before_admission {
                assert!(snapshot.entries.is_empty(), "no executor was admitted");
            } else {
                assert_eq!(snapshot.entries.len(), 1);
                assert_eq!(snapshot.entries[0].owner.kind, "agent_process");
                assert_eq!(
                    snapshot.entries[0].owner.parent_intent.as_deref(),
                    Some(owner.intent_id.as_str())
                );
            }
        }
    }

    #[tokio::test]
    async fn dropping_unknown_local_connector_keeps_placed_work_unresolved() {
        use rupu_runtime::managed_work::{self, Context, IntentState};
        let temp = tempfile::tempdir().unwrap();
        let context =
            Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let mut fake = FakeConnector::completed();
        fake.pause_before_admission = true;
        let conn = Arc::new(fake);
        let dispatcher =
            FleetUnitDispatcher::from_connector(conn.clone(), context.global_dir.clone(), None);
        let task = tokio::spawn(managed_work::scope(Some(context.clone()), async move {
            dispatcher.dispatch_unit(make_unit(), "unknown_alias").await
        }));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !conn.calls.lock().unwrap().contains(&"launch_agent") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let snapshot = context.snapshot(20).unwrap();
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].owner.kind, "placed_unit");
        assert_eq!(snapshot.entries[0].state, IntentState::Running);
    }

    #[tokio::test]
    async fn managed_dispatch_classifies_actual_transport_and_preserves_local_lineage() {
        use rupu_runtime::managed_work::{self, Context};
        for external in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let context =
                Context::activate(temp.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
            let mut fake = FakeConnector::completed();
            fake.external = external;
            // Keep the receipt unresolved: terminal status without complete
            // coverage is not evidence that the launched unit fully drained.
            fake.coverage_incomplete = true;
            let conn = Arc::new(fake);
            let dispatcher =
                FleetUnitDispatcher::from_connector(conn.clone(), context.global_dir.clone(), None);
            let result = managed_work::scope(
                Some(context.clone()),
                dispatcher.dispatch_unit(make_unit(), "alias_that_may_be_local"),
            )
            .await
            .unwrap();
            assert!(matches!(result.coverage, UnitCoverage::Partial { .. }));
            let kind = if external {
                "remote_unit"
            } else {
                "placed_unit"
            };
            let owner = context
                .find_owner(kind, "alias_that_may_be_local/r")
                .unwrap();
            let snapshot = context.snapshot(20).unwrap();
            if external {
                assert_eq!(snapshot.total_remote_unresolved, 1);
                assert!(snapshot.entries.is_empty());
                assert!(conn.launch_context.lock().unwrap().is_none());
            } else {
                assert_eq!(snapshot.total_remote_unresolved, 0);
                assert_eq!(snapshot.entries[0].owner, owner);
                assert_eq!(conn.launch_context.lock().unwrap().as_ref(), Some(&owner));
            }
            assert!(conn.calls.lock().unwrap().contains(&"launch_agent"));
        }
    }

    /// `from_connector` with a fake that returns the real envelope
    /// `{"run":{"status":"completed","final_output":"fake-out"}}` on the
    /// first `get_run` poll → output "fake-out", success true.
    /// A placed run that is not registered on the host for its first polls
    /// still completes.
    ///
    /// `launch_agent` returns as soon as the DETACHED remote command is
    /// spawned, so the run record on the host is created asynchronously. The
    /// first poll therefore races registration and previously aborted the
    /// whole step: any `get_run` error propagated immediately, and the ssh
    /// connector reports a not-yet-known run as
    /// "does not support `rupu run show`" — which named the wrong subsystem
    /// and made a healthy remote run look like a transport capability gap.
    ///
    /// Measured before the fix: a placed step from a small workspace won the
    /// race and passed, while the same step from a 57 MB workspace lost it
    /// every time — because `workspace: sync` stages files before the remote
    /// `rupu` starts. The delay scales with the workspace, so it cannot be
    /// waited out with a fixed constant.
    #[tokio::test]
    async fn placed_run_survives_a_slow_remote_startup() {
        // Enough polls to fail the old code (which aborted on the very first
        // error) without making the test itself slow.
        let conn = Arc::new(FakeConnector::completed_after_startup_delay(5));
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(
            out.success,
            "a run that registers late must still be reported as completed"
        );
        assert_eq!(out.output, "fake-out");
    }

    #[tokio::test]
    async fn fleet_dispatch_reads_final_output_from_mirror() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert_eq!(out.output, "fake-out");
        assert!(out.success);
        assert!(out.error.is_none());
    }

    /// The dispatcher must join the coordinator-side mirror AFTER it observes
    /// terminal and BEFORE it returns the outcome. This process is the
    /// `rupu workflow run` CLI, which exits as soon as the workflow completes;
    /// the SSH connector's tail pump is a spawned task that dies with it. If
    /// the join is missing (or happens before the terminal poll), the
    /// mirrored transcript is truncated at whatever the tail delivered.
    #[tokio::test]
    async fn dispatch_joins_mirror_after_terminal_and_before_returning() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(out.success);

        let calls = conn.calls.lock().unwrap().clone();
        let last_get_run = calls
            .iter()
            .rposition(|c| *c == "get_run")
            .expect("dispatcher polled get_run");
        let join = calls
            .iter()
            .position(|c| *c == "await_run_mirror")
            .expect("dispatcher must call await_run_mirror before returning a terminal outcome");
        assert!(
            join > last_get_run,
            "await_run_mirror must follow the terminal get_run poll (calls: {calls:?})"
        );
    }

    /// `from_connector` with a fake that returns a failed envelope
    /// `{"run":{"status":"failed","error_message":"boom"}}` → success false,
    /// error contains "boom" (prefers error_message over status literal).
    #[tokio::test]
    async fn fleet_dispatch_failed_run_surfaces_error_message() {
        let conn = Arc::new(FakeConnector::failed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(!out.success);
        let err = out.error.expect("failed run must have an error field");
        assert!(err.contains("boom"), "expected 'boom' in error, got: {err}");
    }

    #[tokio::test]
    async fn a_completed_unit_carries_its_coverage_stream() {
        let mut conn = FakeConnector::completed();
        conn.coverage = b"stream".to_vec();
        let conn = Arc::new(conn);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert_eq!(out.coverage, UnitCoverage::Stream(b"stream".to_vec()));
    }

    #[tokio::test]
    async fn a_failed_unit_still_carries_its_coverage() {
        let mut conn = FakeConnector::failed();
        conn.coverage = b"stream".to_vec();
        let d = FleetUnitDispatcher::from_connector(Arc::new(conn), PathBuf::from("/g"), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(!out.success);
        assert_eq!(out.coverage, UnitCoverage::Stream(b"stream".to_vec()));
    }

    /// The reason is the connector's alone: the runner's warning names the
    /// host, so naming it here too printed it twice.
    #[tokio::test]
    async fn a_connector_that_cannot_deliver_is_unavailable() {
        let mut conn = FakeConnector::completed();
        conn.coverage_fails = true;
        let d = FleetUnitDispatcher::from_connector(Arc::new(conn), PathBuf::from("/g"), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(
            matches!(&out.coverage, UnitCoverage::Unavailable(m) if m.contains("down") && !m.contains("h1")),
            "{:?}",
            out.coverage
        );
    }

    /// A terminal read the transport could not confirm whole (SSH whose final
    /// pull did not land) is merged with a warning, never silently.
    #[tokio::test]
    async fn a_terminal_read_the_transport_cannot_confirm_is_partial() {
        let mut conn = FakeConnector::completed();
        conn.coverage = b"tailed".to_vec();
        conn.coverage_incomplete = true;
        let d = FleetUnitDispatcher::from_connector(Arc::new(conn), PathBuf::from("/g"), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(
            matches!(&out.coverage, UnitCoverage::Partial { bytes, reason }
                if bytes == b"tailed" && reason.contains("final copy")),
            "{:?}",
            out.coverage
        );
    }

    #[tokio::test]
    async fn a_launch_failure_carries_nothing() {
        let d = FleetUnitDispatcher::from_connector(
            Arc::new(UnreachableConnector),
            PathBuf::from("/g"),
            None,
        );
        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
    }

    /// A workspace delta that cannot be collected fails the unit — but the
    /// coverage stream was already collected and rides the failure.
    #[tokio::test]
    async fn a_delta_collection_failure_still_carries_the_coverage() {
        let mut conn = FakeConnector::completed();
        conn.coverage = b"stream".to_vec();
        let d = FleetUnitDispatcher::from_connector(Arc::new(conn), PathBuf::from("/g"), None);
        let mut unit = make_unit();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("f.txt"), "hi").unwrap();
        unit.workspace = Some(prepared_ws(&d, ws.path()).await);

        let err = d.dispatch_unit(unit, "h1").await.unwrap_err();
        assert!(err.to_string().contains("host went away"), "{err}");
        assert_eq!(err.coverage, UnitCoverage::Stream(b"stream".to_vec()));
    }

    /// Same, when the delta arrives but does not decode.
    #[tokio::test]
    async fn a_delta_decode_failure_still_carries_the_coverage() {
        let mut conn = FakeConnector::completed();
        conn.coverage = b"stream".to_vec();
        conn.delta = Some(Vec::new());
        let d = FleetUnitDispatcher::from_connector(Arc::new(conn), PathBuf::from("/g"), None);
        let mut unit = make_unit();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("f.txt"), "hi").unwrap();
        unit.workspace = Some(prepared_ws(&d, ws.path()).await);

        let err = d.dispatch_unit(unit, "h1").await.unwrap_err();
        assert!(err.to_string().contains("too short"), "{err}");
        assert_eq!(err.coverage, UnitCoverage::Stream(b"stream".to_vec()));
    }

    /// A poll error after the run was observed is real (the host knows the
    /// run), so the unit's coverage is collected before the error returns.
    #[tokio::test(start_paused = true)]
    async fn a_poll_error_after_the_run_was_observed_carries_its_coverage() {
        let mut conn = FakeConnector::completed();
        conn.non_terminal_polls = std::sync::atomic::AtomicU32::new(1);
        conn.poll_error_after_running = true;
        conn.coverage = b"partial".to_vec();
        let d = FleetUnitDispatcher::from_connector(Arc::new(conn), PathBuf::from("/g"), None);

        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert!(err.to_string().contains("host went away"), "{err}");
        assert!(
            matches!(&err.coverage, UnitCoverage::Partial { bytes, reason }
                if bytes == b"partial" && reason.contains("may still have been running")),
            "a snapshot of a unit that may still be running is Partial even when the \
             transport calls its read complete: {:?}",
            err.coverage
        );
    }

    /// A wall-clock timeout on a run the host showed to be alive still
    /// collects what the run recorded so far.
    #[tokio::test(start_paused = true)]
    async fn a_wall_timeout_on_a_started_run_carries_its_coverage() {
        let mut conn = FakeConnector::alive_but_unobservable_for(u32::MAX);
        conn.coverage = b"partial".to_vec();
        let d = FleetUnitDispatcher::from_connector(Arc::new(conn), PathBuf::from("/g"), None);

        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            matches!(&err.coverage, UnitCoverage::Partial { bytes, reason }
                if bytes == b"partial" && reason.contains("may still have been running")),
            "{:?}",
            err.coverage
        );
    }

    /// A run the host never showed has no stream: it is `NotLaunched`, and the
    /// dispatcher does not even ask for one.
    #[tokio::test(start_paused = true)]
    async fn a_never_started_run_carries_nothing_and_asks_for_nothing() {
        let mut conn = FakeConnector::completed_after_startup_delay(u32::MAX);
        conn.coverage = b"would-be-stream".to_vec();
        let conn = Arc::new(conn);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert!(err.to_string().contains("never registered"), "{err}");
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        assert!(
            !conn.calls.lock().unwrap().contains(&"unit_coverage"),
            "a never-started run must not be asked for coverage"
        );
    }

    /// A fake fleet `HostConnector` (never overrides `pause_run`/`resume_run`)
    /// surfaces `HostConnector`'s default `Unsupported` for both — the fleet
    /// dispatch path has no pause/resume routing (T5's SSH/HttpCp remote
    /// reach is a `HostConnector`-level concern; fan-out unit control is a
    /// separate follow-up), so a caller reaching a fleet-dispatched unit
    /// through this connector gets a clear error, never a silent no-op.
    #[tokio::test]
    async fn fleet_pause_resume_are_unsupported_by_default() {
        let conn = FakeConnector::completed();
        assert!(matches!(
            conn.pause_run("run_x").await,
            Err(HostConnectorError::Unsupported(_))
        ));
        assert!(matches!(
            conn.resume_run("run_x").await,
            Err(HostConnectorError::Unsupported(_))
        ));
    }

    /// `from_connector` with a fake whose `launch_agent` returns `Unreachable`
    /// → `dispatch_unit` returns `Err`.
    #[tokio::test]
    async fn fleet_dispatch_unreachable_host_errors() {
        let conn = Arc::new(UnreachableConnector);
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let result = d.dispatch_unit(make_unit(), "h1").await;
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("unreachable") || msg.contains("h1 is down"));
    }

    /// A plain workflow (no `distribute:` / `host:` step) needs no fleet
    /// dispatcher — the fast path returns `None` without building a registry.
    #[test]
    fn build_dispatcher_none_for_plain_workflow() {
        let dir = tempfile::tempdir().unwrap();
        let wf = rupu_orchestrator::Workflow::parse(
            r#"
name: plain
steps:
  - id: a
    agent: x
    prompt: "p"
"#,
        )
        .unwrap();
        let store = Arc::new(rupu_orchestrator::runs::RunStore::new(
            dir.path().join("runs"),
        ));
        let got = build_dispatcher_if_needed(
            &wf,
            dir.path(),
            None,
            store,
            rupu_config::PricingConfig::default(),
        );
        assert!(got.is_none(), "plain workflow must not get a dispatcher");
    }

    /// A workflow with a host-placed linear step needs a fleet dispatcher.
    #[test]
    fn build_dispatcher_some_for_host_placed_step() {
        let dir = tempfile::tempdir().unwrap();
        let wf = rupu_orchestrator::Workflow::parse(
            r#"
name: placed
steps:
  - id: a
    agent: x
    prompt: "p"
    host: worker-1
"#,
        )
        .unwrap();
        let store = Arc::new(rupu_orchestrator::runs::RunStore::new(
            dir.path().join("runs"),
        ));
        let got = build_dispatcher_if_needed(
            &wf,
            dir.path(),
            None,
            store,
            rupu_config::PricingConfig::default(),
        );
        assert!(got.is_some(), "host-placed workflow must get a dispatcher");
    }

    // ── Workspace-sync tests ──────────────────────────────────────────────────

    /// Build a one-file tar and wrap it in the dispatcher's wire encoding — the
    /// SAME `encode_delta` path `apply_workspace_deltas` decodes. The resulting
    /// bytes go into the orchestrator `WorkspaceDelta.payload`.
    fn tar_one(path: &str, body: &str) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            b.append_data(&mut header, path, body.as_bytes()).unwrap();
            b.finish().unwrap();
        }
        let delta = rupu_workspace::Delta {
            mode: rupu_workspace::SyncMode::Tar,
            changed: vec![path.to_string()],
            deleted: vec![],
            bytes: buf,
        };
        rupu_cp::host::connector::encode_delta(&delta)
    }

    // ── Pack-once / per-unit-staging ─────────────────────────────────────────
    //
    // The pack was hoisted out of `dispatch_unit` (it ran once per UNIT:
    // 290 units × ~64 s over the same ~51 MB tree on a measured campaign).
    // What must NOT be hoisted with it is the staging: every unit still gets
    // its own directory on the host, and every unit's delta is still
    // collected from that directory. These tests pin that split.

    /// Fake connector that hands out a DISTINCT staged dir per
    /// `stage_workspace` call and records, in order:
    /// * the payload bytes each unit staged,
    /// * the `working_dir` each `launch_agent` received,
    /// * the dir each `collect_workspace_delta` was called with.
    struct StagingRecorder {
        calls: std::sync::Mutex<Vec<&'static str>>,
        staged_payloads: std::sync::Mutex<Vec<Vec<u8>>>,
        launched_working_dirs: std::sync::Mutex<Vec<Option<String>>>,
        collected_dirs: std::sync::Mutex<Vec<String>>,
        next_dir: std::sync::atomic::AtomicU32,
    }

    impl StagingRecorder {
        fn new() -> Self {
            Self {
                calls: Default::default(),
                staged_payloads: Default::default(),
                launched_working_dirs: Default::default(),
                collected_dirs: Default::default(),
                next_dir: std::sync::atomic::AtomicU32::new(0),
            }
        }
    }

    #[async_trait]
    impl HostConnector for StagingRecorder {
        async fn ship_skills(
            &self,
            _: &rupu_cp::host::skill_ship::SkillBundle,
        ) -> Result<
            rupu_cp::host::skill_ship::ShipOutcome,
            rupu_cp::host::connector::HostConnectorError,
        > {
            Ok(rupu_cp::host::skill_ship::ShipOutcome::NotNeeded)
        }

        async fn info(&self) -> Result<HostInfo, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_run(&self, _req: LaunchRequest) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_agent(
            &self,
            req: AgentLaunchRequest,
        ) -> Result<String, HostConnectorError> {
            self.calls.lock().unwrap().push("launch_agent");
            self.launched_working_dirs
                .lock()
                .unwrap()
                .push(req.working_dir.clone());
            Ok("run_staged".to_string())
        }
        async fn start_session(
            &self,
            _req: SessionStartRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn send_session_turn(
            &self,
            _req: SendMessageRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn list_runs(
            &self,
            _params: RunListQuery,
        ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
            unimplemented!()
        }
        async fn get_run(&self, _run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
            Ok(serde_json::json!({
                "run": { "status": "completed", "final_output": "staged-out" }
            }))
        }
        async fn approve_run(&self, _run_id: &str, _mode: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn reject_run(
            &self,
            _run_id: &str,
            _reason: Option<&str>,
        ) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn cancel_run(&self, _run_id: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn stream_run_events(
            &self,
            _run_id: &str,
        ) -> Result<EventByteStream, HostConnectorError> {
            unimplemented!()
        }
        async fn get_transcript(
            &self,
            _path: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn land_run_netflow(
            &self,
            _run_id: &str,
            _terminal: bool,
            _runs_root: &std::path::Path,
        ) -> Result<rupu_cp::host::connector::NetflowLanding, HostConnectorError> {
            Ok(rupu_cp::host::connector::NetflowLanding::NotNeeded)
        }
        async fn unit_coverage(
            &self,
            _run_id: &str,
        ) -> Result<rupu_cp::host::connector::CoverageRead, HostConnectorError> {
            Ok(rupu_cp::host::connector::CoverageRead {
                bytes: Vec::new(),
                complete: true,
            })
        }
        async fn list_messages(
            &self,
            _id: &str,
            _q: rupu_runtime::services::operator::ViewQuery,
        ) -> Result<rupu_runtime::services::operator::MessagesView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn send_operator_message(
            &self,
            _id: &str,
            _msg: rupu_cp::host::connector::OperatorMessageRequest,
        ) -> Result<rupu_runtime::services::operator::OperatorSendReply, HostConnectorError>
        {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn run_board(
            &self,
            _id: &str,
        ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn pull_finding_artifact(
            &self,
            _sha256: &str,
            _dest: &std::path::Path,
            _max_bytes: u64,
        ) -> Result<(), HostConnectorError> {
            Err(HostConnectorError::Unsupported("test double".into()))
        }
        async fn proxy_get_json(
            &self,
            _path_and_query: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn stage_workspace(&self, payload: Vec<u8>) -> Result<String, HostConnectorError> {
            self.calls.lock().unwrap().push("stage_workspace");
            self.staged_payloads.lock().unwrap().push(payload);
            let n = self
                .next_dir
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(format!("/cache/workspace-sync/unit-{n}/work"))
        }
        async fn collect_workspace_delta(
            &self,
            working_dir: &str,
        ) -> Result<Vec<u8>, HostConnectorError> {
            self.calls.lock().unwrap().push("collect_workspace_delta");
            self.collected_dirs
                .lock()
                .unwrap()
                .push(working_dir.to_string());
            // Name the file after the dir so the caller can tell whose delta
            // came back from where.
            let leaf = working_dir.trim_start_matches('/').replace('/', "_");
            Ok(tar_one(&format!("{leaf}.txt"), "edited"))
        }
        async fn discard_workspace(&self, _working_dir: &str) -> Result<(), HostConnectorError> {
            self.calls.lock().unwrap().push("discard_workspace");
            Ok(())
        }
    }

    /// The whole point of the hoist, at the dispatcher's own seam: N units
    /// share ONE packed payload, and each still gets its OWN staged directory,
    /// launches against that directory, and has its delta collected from it.
    ///
    /// Before the hoist, `dispatch_unit` packed the coordinator workspace
    /// itself, so N units meant N packs of the identical tree. This test is
    /// the "not hoisted too far" half: sharing the packed INPUT must not
    /// become sharing a working directory.
    #[tokio::test]
    async fn units_share_one_pack_but_never_a_staged_directory() {
        let conn = Arc::new(StagingRecorder::new());
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        // ONE pack for the whole step — exactly what `run_fanout_step` does.
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("f.txt"), "hi").unwrap();
        let packed = prepared_ws(&d, ws.path()).await;

        let mut outcomes = Vec::new();
        for idx in 0..3 {
            let mut unit = make_unit();
            unit.index = idx;
            unit.workspace = Some(packed.clone());
            outcomes.push(d.dispatch_unit(unit, "h1").await.unwrap());
        }

        // --- One pack, staged three times, byte-identical every time ---
        let staged = conn.staged_payloads.lock().unwrap().clone();
        assert_eq!(staged.len(), 3, "each unit stages for itself");
        assert!(
            staged.iter().all(|p| p.as_slice() == packed.bytes()),
            "every unit must stage the step's single packed payload"
        );

        // --- …but each unit got its OWN staged directory ---
        let dirs = conn.launched_working_dirs.lock().unwrap().clone();
        assert_eq!(
            dirs,
            vec![
                Some("/cache/workspace-sync/unit-0/work".to_string()),
                Some("/cache/workspace-sync/unit-1/work".to_string()),
                Some("/cache/workspace-sync/unit-2/work".to_string()),
            ],
            "units must never share a working directory"
        );

        // --- …and each unit's delta was collected from its own directory ---
        let collected = conn.collected_dirs.lock().unwrap().clone();
        assert_eq!(
            collected,
            vec![
                "/cache/workspace-sync/unit-0/work".to_string(),
                "/cache/workspace-sync/unit-1/work".to_string(),
                "/cache/workspace-sync/unit-2/work".to_string(),
            ],
            "collect_workspace_delta must still run per unit, on that unit's dir"
        );

        // --- …and each outcome carries that unit's own delta ---
        for (idx, out) in outcomes.iter().enumerate() {
            assert!(out.success);
            let delta = out
                .workspace_delta
                .as_ref()
                .unwrap_or_else(|| panic!("unit {idx} must return a delta"));
            assert_eq!(
                delta.changed,
                vec![format!("cache_workspace-sync_unit-{idx}_work.txt")],
                "unit {idx}'s delta must be its own, not another unit's"
            );
        }
    }

    /// A unit with no workspace (`workspace: none`) must not stage anything
    /// and must launch with `working_dir: None` — unchanged by the hoist.
    #[tokio::test]
    async fn workspace_none_unit_launches_with_no_working_dir() {
        let conn = Arc::new(StagingRecorder::new());
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(out.success);
        assert!(
            out.workspace_delta.is_none(),
            "a self-contained unit returns no delta"
        );
        assert_eq!(
            conn.launched_working_dirs.lock().unwrap().clone(),
            vec![None],
            "workspace: none must launch with working_dir: None"
        );
        let calls = conn.calls.lock().unwrap().clone();
        assert!(
            !calls.contains(&"stage_workspace"),
            "workspace: none must never stage: {calls:?}"
        );
        assert!(
            !calls.contains(&"collect_workspace_delta"),
            "workspace: none must never collect a delta: {calls:?}"
        );
    }

    /// A transport that does not support workspace sync (default trait impls)
    /// surfaces a clear Unsupported error through the dispatcher.
    #[tokio::test]
    async fn workspace_sync_on_unsupported_transport_errors() {
        // UnreachableConnector inherits the default stage_workspace = Unsupported.
        let conn = Arc::new(UnreachableConnector);
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let mut unit = make_unit();
        // Use a real dir so `pack` succeeds and `stage_workspace` (the default
        // Unsupported impl) is the genuine failure point.
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("f.txt"), "hi").unwrap();
        unit.workspace = Some(prepared_ws(&d, ws.path()).await);
        let err = d.dispatch_unit(unit, "h1").await.unwrap_err();
        let msg = err.to_string();
        // `UnreachableConnector` inherits the default `stage_workspace` impl
        // which returns `HostConnectorError::Unsupported("workspace sync")`.
        // The dispatcher must surface that — NOT silently fall through to the
        // launch step before staging is complete.
        assert!(
            msg.contains("workspace sync") || msg.contains("unsupported"),
            "expected unsupported-workspace-sync error, got: {msg}"
        );
    }

    /// apply_workspace_deltas bridges to the rupu-workspace tar codec: two
    /// disjoint tar deltas apply cleanly.
    #[tokio::test]
    async fn apply_bridges_to_workspace_codec() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let ws = tempfile::tempdir().unwrap();
        // Build two disjoint tar-mode orchestrator deltas via the same encode
        // path the dispatcher uses (payload = wire-encoded one-file tar delta).
        let a = rupu_orchestrator::runner::WorkspaceDelta {
            changed: vec!["a.txt".into()],
            deleted: vec![],
            payload: tar_one("a.txt", "A"),
        };
        let b = rupu_orchestrator::runner::WorkspaceDelta {
            changed: vec!["b.txt".into()],
            deleted: vec![],
            payload: tar_one("b.txt", "B"),
        };
        d.apply_workspace_deltas(ws.path(), &[a, b]).await.unwrap();
        assert!(ws.path().join("a.txt").exists());
        assert!(ws.path().join("b.txt").exists());
    }

    /// `rupu-workspace` names the tag log by path; `rupu-coverage` owns the
    /// file. They must agree, or a delta's log would be written as a file.
    #[test]
    fn workspace_tag_log_path_matches_coverage() {
        let ws = std::path::Path::new("/ws");
        assert_eq!(
            rupu_coverage::TagLog::for_workspace(ws).path,
            ws.join(rupu_workspace::TAG_LOG_PATH)
        );
    }

    fn tar_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            for (path, body) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                b.append_data(&mut header, path, body.as_bytes()).unwrap();
            }
            b.finish().unwrap();
        }
        buf
    }

    fn tag_line(id: &str, finding: &str, tag: &str) -> String {
        serde_json::to_string(&rupu_coverage::TagEvent {
            id: id.into(),
            finding_id: finding.into(),
            op: rupu_coverage::TagOp::Add,
            tag: rupu_coverage::Tag::parse(tag).unwrap(),
            by: rupu_coverage::TagActor::operator(rupu_coverage::OperatorSurface::Cli),
            at: chrono::Utc::now(),
        })
        .unwrap()
            + "\n"
    }

    /// Two units' unstripped deltas both carry the tag log: their events merge
    /// into the coordinator's log by id, next to the event an operator wrote
    /// meanwhile, and the shared path is no conflict.
    #[tokio::test]
    async fn apply_workspace_deltas_merges_each_units_tag_log() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let ws = tempfile::tempdir().unwrap();
        let log = rupu_coverage::TagLog::for_workspace(ws.path());
        let shared = tag_line("tge_shared", "fnd_a", "shared");
        std::fs::create_dir_all(log.path.parent().unwrap()).unwrap();
        std::fs::write(
            &log.path,
            shared.clone() + &tag_line("tge_op", "fnd_a", "from-operator"),
        )
        .unwrap();
        let unit = |file: &str, event: String| {
            let tag_log = shared.clone() + &event;
            to_orchestrator_delta(&rupu_workspace::Delta {
                mode: rupu_workspace::SyncMode::Tar,
                changed: vec![
                    rupu_workspace::TAG_LOG_PATH.into(),
                    format!("{}.lock", rupu_workspace::TAG_LOG_PATH),
                    file.into(),
                ],
                deleted: vec![],
                bytes: tar_of(&[
                    (rupu_workspace::TAG_LOG_PATH, tag_log.as_str()),
                    (&format!("{}.lock", rupu_workspace::TAG_LOG_PATH), ""),
                    (file, "x"),
                ]),
            })
        };
        let deltas = [
            unit("one.txt", tag_line("tge_u1", "fnd_b", "from-unit-1")),
            unit("two.txt", tag_line("tge_u2", "fnd_c", "from-unit-2")),
        ];
        d.apply_workspace_deltas(ws.path(), &deltas).await.unwrap();

        let ids: Vec<String> = rupu_coverage::read_tag_events(&log)
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, ["tge_shared", "tge_op", "tge_u1", "tge_u2"]);
        assert!(ws.path().join("one.txt").exists() && ws.path().join("two.txt").exists());
    }

    /// A tag log that can't be merged is a warning: the units' files still
    /// apply. (The log path is a directory, which fails even as root.)
    #[tokio::test]
    async fn apply_workspace_deltas_keeps_the_files_when_the_tag_merge_fails() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(rupu_workspace::TAG_LOG_PATH)).unwrap();
        let line = tag_line("tge_u1", "fnd_b", "from-unit");
        let delta = to_orchestrator_delta(&rupu_workspace::Delta {
            mode: rupu_workspace::SyncMode::Tar,
            changed: vec![rupu_workspace::TAG_LOG_PATH.into(), "one.txt".into()],
            deleted: vec![],
            bytes: tar_of(&[
                (rupu_workspace::TAG_LOG_PATH, line.as_str()),
                ("one.txt", "x"),
            ]),
        });
        d.apply_workspace_deltas(ws.path(), &[delta]).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.path().join("one.txt")).unwrap(),
            "x"
        );
    }

    /// `strip_delta_coverage` bridges to `rupu_workspace::Delta::without_coverage`
    /// through the wire codec: the root `.rupu/coverage/` file leaves the
    /// payload and the lists, everything else applies.
    #[tokio::test]
    async fn strip_delta_coverage_bridges_to_the_workspace_codec() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            for (path, body) in [
                ("src.txt", "S"),
                (".rupu/coverage/t1/findings.jsonl", "{}\n"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                b.append_data(&mut header, path, body.as_bytes()).unwrap();
            }
            b.finish().unwrap();
        }
        let codec = rupu_workspace::Delta {
            mode: rupu_workspace::SyncMode::Tar,
            changed: vec![".rupu/coverage/t1/findings.jsonl".into(), "src.txt".into()],
            deleted: vec![".rupu/coverage/old.jsonl".into()],
            bytes: buf,
        };
        let stripped = d
            .strip_delta_coverage(&to_orchestrator_delta(&codec))
            .await
            .unwrap();
        assert_eq!(stripped.changed, vec!["src.txt".to_string()]);
        assert!(stripped.deleted.is_empty());

        let ws = tempfile::tempdir().unwrap();
        d.apply_workspace_deltas(ws.path(), &[stripped])
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src.txt")).unwrap(),
            "S"
        );
        assert!(!ws.path().join(".rupu/coverage").exists());
    }

    /// A payload that does not decode is an error, which the runner answers by
    /// applying the delta whole — never by dropping it.
    #[tokio::test]
    async fn strip_delta_coverage_reports_an_undecodable_payload() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let bad = rupu_orchestrator::runner::WorkspaceDelta {
            changed: vec![],
            deleted: vec![],
            payload: Vec::new(),
        };
        assert!(d.strip_delta_coverage(&bad).await.is_err());
    }

    /// Two deltas that both touch the same path → `WorkspaceConflict` whose
    /// `paths` name the conflicting file.  Validates the bridge's
    /// `SyncError::Conflict → WorkspaceConflict` mapping.
    #[tokio::test]
    async fn apply_workspace_deltas_conflict_on_overlapping_paths() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let ws = tempfile::tempdir().unwrap();
        // Two deltas that both claim to change "shared.txt".
        let a = rupu_orchestrator::runner::WorkspaceDelta {
            changed: vec!["shared.txt".into()],
            deleted: vec![],
            payload: tar_one("shared.txt", "from-unit-A"),
        };
        let b = rupu_orchestrator::runner::WorkspaceDelta {
            changed: vec!["shared.txt".into()],
            deleted: vec![],
            payload: tar_one("shared.txt", "from-unit-B"),
        };
        let err = d
            .apply_workspace_deltas(ws.path(), &[a, b])
            .await
            .expect_err("overlapping deltas must conflict");
        // The conflict error must name the colliding path.
        let WorkspaceConflict(paths) = err;
        assert!(
            paths.iter().any(|p| p.contains("shared.txt")),
            "conflict paths must include 'shared.txt', got: {paths:?}"
        );
    }

    // ── Workspace-sync scratch-cleanup tests (T4, deferred from T2) ──────────
    //
    // `stage_workspace` succeeded (the unit has remote scratch on disk) but
    // the unit never reaches `collect_workspace_delta` — either because
    // `launch_agent` errors right after staging, or because the poll loop
    // times out. Both are leak paths unless the dispatcher calls
    // `discard_workspace` before returning the error.

    /// Fake connector: `stage_workspace` succeeds (returns a fixed dir),
    /// `launch_agent` always fails, and `discard_workspace` records whether
    /// it was called and with which dir — the launch-failure leak path.
    struct StageOkLaunchFailsConnector {
        staged_dir: &'static str,
        discard_called_with: std::sync::Mutex<Option<String>>,
    }

    impl StageOkLaunchFailsConnector {
        fn new(staged_dir: &'static str) -> Self {
            Self {
                staged_dir,
                discard_called_with: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl HostConnector for StageOkLaunchFailsConnector {
        async fn ship_skills(
            &self,
            _: &rupu_cp::host::skill_ship::SkillBundle,
        ) -> Result<
            rupu_cp::host::skill_ship::ShipOutcome,
            rupu_cp::host::connector::HostConnectorError,
        > {
            Ok(rupu_cp::host::skill_ship::ShipOutcome::NotNeeded)
        }

        async fn info(&self) -> Result<HostInfo, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_run(&self, _req: LaunchRequest) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_agent(
            &self,
            _req: AgentLaunchRequest,
        ) -> Result<String, HostConnectorError> {
            Err(HostConnectorError::Unreachable(
                "launch failed after staging".to_string(),
            ))
        }
        async fn start_session(
            &self,
            _req: SessionStartRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn send_session_turn(
            &self,
            _req: SendMessageRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn list_runs(
            &self,
            _params: RunListQuery,
        ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
            unimplemented!()
        }
        async fn get_run(&self, _run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn approve_run(&self, _run_id: &str, _mode: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn reject_run(
            &self,
            _run_id: &str,
            _reason: Option<&str>,
        ) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn cancel_run(&self, _run_id: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn stream_run_events(
            &self,
            _run_id: &str,
        ) -> Result<EventByteStream, HostConnectorError> {
            unimplemented!()
        }
        async fn get_transcript(
            &self,
            _path: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn land_run_netflow(
            &self,
            _run_id: &str,
            _terminal: bool,
            _runs_root: &std::path::Path,
        ) -> Result<rupu_cp::host::connector::NetflowLanding, HostConnectorError> {
            Ok(rupu_cp::host::connector::NetflowLanding::NotNeeded)
        }
        async fn unit_coverage(
            &self,
            _run_id: &str,
        ) -> Result<rupu_cp::host::connector::CoverageRead, HostConnectorError> {
            Ok(rupu_cp::host::connector::CoverageRead {
                bytes: Vec::new(),
                complete: true,
            })
        }
        async fn list_messages(
            &self,
            _id: &str,
            _q: rupu_runtime::services::operator::ViewQuery,
        ) -> Result<rupu_runtime::services::operator::MessagesView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn send_operator_message(
            &self,
            _id: &str,
            _msg: rupu_cp::host::connector::OperatorMessageRequest,
        ) -> Result<rupu_runtime::services::operator::OperatorSendReply, HostConnectorError>
        {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn run_board(
            &self,
            _id: &str,
        ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn pull_finding_artifact(
            &self,
            _sha256: &str,
            _dest: &std::path::Path,
            _max_bytes: u64,
        ) -> Result<(), HostConnectorError> {
            Err(HostConnectorError::Unsupported("test double".into()))
        }
        async fn proxy_get_json(
            &self,
            _path_and_query: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn stage_workspace(&self, _payload: Vec<u8>) -> Result<String, HostConnectorError> {
            Ok(self.staged_dir.to_string())
        }
        async fn collect_workspace_delta(
            &self,
            _working_dir: &str,
        ) -> Result<Vec<u8>, HostConnectorError> {
            unimplemented!("collect must never run when launch_agent fails before it")
        }
        async fn discard_workspace(&self, working_dir: &str) -> Result<(), HostConnectorError> {
            *self.discard_called_with.lock().unwrap() = Some(working_dir.to_string());
            Ok(())
        }
    }

    /// After a successful `stage_workspace`, a `launch_agent` failure must
    /// trigger `discard_workspace(&staged_dir)` before the dispatcher returns
    /// its error — otherwise the remote scratch dir leaks forever since
    /// `collect_workspace_delta` never runs.
    #[tokio::test]
    async fn launch_failure_after_stage_discards_scratch() {
        let conn = Arc::new(StageOkLaunchFailsConnector::new(
            "/cache/workspace-sync/leak-1/work",
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let mut unit = make_unit();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("f.txt"), "hi").unwrap();
        unit.workspace = Some(prepared_ws(&d, ws.path()).await);

        let err = d.dispatch_unit(unit, "h1").await.unwrap_err();
        assert!(err.to_string().contains("launch failed after staging"));

        assert_eq!(
            conn.discard_called_with.lock().unwrap().as_deref(),
            Some("/cache/workspace-sync/leak-1/work"),
            "discard_workspace must be called with the staged dir after launch_agent fails"
        );
    }

    /// Fake connector: `stage_workspace` and `launch_agent` succeed, but
    /// `get_run` always reports a non-terminal status — forcing the poll
    /// loop to exhaust `POLL_MAX_ATTEMPTS` and time out. `discard_workspace`
    /// records whether it was called — the poll-timeout leak path.
    struct StageOkPollNeverTerminalConnector {
        staged_dir: &'static str,
        discard_called_with: std::sync::Mutex<Option<String>>,
        /// The `terminal` flag `land_run_netflow` was last called with.
        netflow_terminal: std::sync::Mutex<Option<bool>>,
    }

    impl StageOkPollNeverTerminalConnector {
        fn new(staged_dir: &'static str) -> Self {
            Self {
                staged_dir,
                discard_called_with: std::sync::Mutex::new(None),
                netflow_terminal: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl HostConnector for StageOkPollNeverTerminalConnector {
        async fn ship_skills(
            &self,
            _: &rupu_cp::host::skill_ship::SkillBundle,
        ) -> Result<
            rupu_cp::host::skill_ship::ShipOutcome,
            rupu_cp::host::connector::HostConnectorError,
        > {
            Ok(rupu_cp::host::skill_ship::ShipOutcome::NotNeeded)
        }

        async fn info(&self) -> Result<HostInfo, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_run(&self, _req: LaunchRequest) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn launch_agent(
            &self,
            _req: AgentLaunchRequest,
        ) -> Result<String, HostConnectorError> {
            Ok("run_timeout".to_string())
        }
        async fn start_session(
            &self,
            _req: SessionStartRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn send_session_turn(
            &self,
            _req: SendMessageRequest,
        ) -> Result<String, HostConnectorError> {
            unimplemented!()
        }
        async fn list_runs(
            &self,
            _params: RunListQuery,
        ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
            unimplemented!()
        }
        async fn get_run(&self, _run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
            Ok(serde_json::json!({ "run": { "status": "running" } }))
        }
        async fn approve_run(&self, _run_id: &str, _mode: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn reject_run(
            &self,
            _run_id: &str,
            _reason: Option<&str>,
        ) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn cancel_run(&self, _run_id: &str) -> Result<(), HostConnectorError> {
            unimplemented!()
        }
        async fn stream_run_events(
            &self,
            _run_id: &str,
        ) -> Result<EventByteStream, HostConnectorError> {
            unimplemented!()
        }
        async fn get_transcript(
            &self,
            _path: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn land_run_netflow(
            &self,
            _run_id: &str,
            terminal: bool,
            _runs_root: &std::path::Path,
        ) -> Result<rupu_cp::host::connector::NetflowLanding, HostConnectorError> {
            // A mirroring transport (SSH): the record would come from its
            // mirror, which a run the coordinator stopped watching never
            // reaches, so none is written here.
            *self.netflow_terminal.lock().unwrap() = Some(terminal);
            Ok(rupu_cp::host::connector::NetflowLanding::ByMirror)
        }
        async fn unit_coverage(
            &self,
            _run_id: &str,
        ) -> Result<rupu_cp::host::connector::CoverageRead, HostConnectorError> {
            Ok(rupu_cp::host::connector::CoverageRead {
                bytes: Vec::new(),
                complete: true,
            })
        }
        async fn list_messages(
            &self,
            _id: &str,
            _q: rupu_runtime::services::operator::ViewQuery,
        ) -> Result<rupu_runtime::services::operator::MessagesView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn send_operator_message(
            &self,
            _id: &str,
            _msg: rupu_cp::host::connector::OperatorMessageRequest,
        ) -> Result<rupu_runtime::services::operator::OperatorSendReply, HostConnectorError>
        {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn run_board(
            &self,
            _id: &str,
        ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
            Err(HostConnectorError::Unsupported("fake".into()))
        }
        async fn pull_finding_artifact(
            &self,
            _sha256: &str,
            _dest: &std::path::Path,
            _max_bytes: u64,
        ) -> Result<(), HostConnectorError> {
            Err(HostConnectorError::Unsupported("test double".into()))
        }
        async fn proxy_get_json(
            &self,
            _path_and_query: &str,
        ) -> Result<serde_json::Value, HostConnectorError> {
            unimplemented!()
        }
        async fn stage_workspace(&self, _payload: Vec<u8>) -> Result<String, HostConnectorError> {
            Ok(self.staged_dir.to_string())
        }
        async fn collect_workspace_delta(
            &self,
            _working_dir: &str,
        ) -> Result<Vec<u8>, HostConnectorError> {
            unimplemented!("collect must never run when the poll loop times out")
        }
        async fn discard_workspace(&self, working_dir: &str) -> Result<(), HostConnectorError> {
            *self.discard_called_with.lock().unwrap() = Some(working_dir.to_string());
            Ok(())
        }
    }

    /// After a successful stage + launch, a poll loop that never observes a
    /// terminal status must discard the staged scratch before surfacing the
    /// timeout error — same leak-prevention contract as the launch-failure
    /// arm above. Runs with tokio's paused virtual clock so the 120 ×
    /// 500 ms poll budget (60 s of real time) resolves instantly: with no
    /// other work pending, tokio auto-advances virtual time past each
    /// `sleep`.
    /// A placed run that outlives the OLD fixed budget still completes.
    ///
    /// The previous loop was `for attempt in 0..120` at a flat 500 ms
    /// interval — 60 SECONDS total for a placed run to reach terminal.
    /// Measured on a live host, an enumeration agent ran 103 s and finished
    /// `completed`; the coordinator abandoned it at 60 s, reported the step
    /// failed, and discarded its workspace delta. The work had succeeded and
    /// only the result was thrown away.
    ///
    /// 400 non-terminal polls is comfortably past 120, so this fails against
    /// the old bound and passes against a wall-clock budget.
    #[tokio::test(start_paused = true)]
    async fn placed_run_outliving_the_old_poll_budget_still_completes() {
        let conn = Arc::new(FakeConnector::completed_after_non_terminal_polls(400));
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(
            out.success,
            "a long-running placed run must complete, not time out"
        );
        assert_eq!(out.output, "fake-out");
    }

    #[tokio::test(start_paused = true)]
    async fn poll_timeout_after_stage_discards_scratch() {
        let conn = Arc::new(StageOkPollNeverTerminalConnector::new(
            "/cache/workspace-sync/leak-2/work",
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let mut unit = make_unit();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("f.txt"), "hi").unwrap();
        unit.workspace = Some(prepared_ws(&d, ws.path()).await);

        let err = d.dispatch_unit(unit, "h1").await.unwrap_err();
        assert!(err.to_string().contains("timed out"));

        assert_eq!(
            conn.discard_called_with.lock().unwrap().as_deref(),
            Some("/cache/workspace-sync/leak-2/work"),
            "discard_workspace must be called with the staged dir after a poll timeout"
        );
    }

    /// A launch the host ACCEPTED but whose process died before registering
    /// the run (wrong cwd, missing agent, bad flag …) exhausts the poll
    /// budget. The dispatcher's error must then carry what the remote
    /// process wrote to stderr — the connector kept it — not just "never
    /// registered … does not support `rupu run show`", which is what an
    /// operator spent hours on when the real cause was a dead process.
    /// Paused virtual clock, as in `poll_timeout_after_stage_discards_scratch`.
    #[tokio::test(start_paused = true)]
    async fn never_registered_error_carries_remote_launch_stderr() {
        // Never registers: more startup failures than the poll budget.
        let mut fake = FakeConnector::completed_after_startup_delay(u32::MAX);
        fake.launch_stderr = Some("Error: agent `a` not found under ~/.rupu/agents");
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let err = d
            .dispatch_unit(make_unit(), "h1")
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("never registered"), "{err}");
        assert!(
            err.contains("remote launch stderr"),
            "the diagnostics section must be labelled: {err}"
        );
        assert!(
            err.contains("Error: agent `a` not found under ~/.rupu/agents"),
            "the remote process's own explanation must reach the operator: {err}"
        );
        assert!(
            conn.calls.lock().unwrap().contains(&"launch_diagnostics"),
            "the dispatcher must ask the connector for the launch log"
        );
    }

    // ── Startup-deadline tests ────────────────────────────────────────────────
    //
    // `POLL_MAX_WALL` is the budget for a run that is ALIVE. Applying it to a
    // run that was never observed is what let a dead remote launch hold a
    // fan-out semaphore slot for hours. These three tests pin all three sides
    // of the split: never-observed fails fast, a realistically-slow startup
    // still wins the race (#645), and an observed long run keeps the full
    // wall budget (#649).

    /// A placed run whose `get_run` NEVER succeeds must fail at
    /// [`POLL_MAX_STARTUP`], not at [`POLL_MAX_WALL`].
    ///
    /// Measured in production: a remote agent died at launch
    /// (`save worker record: io rename …: No such file or directory`) and
    /// never wrote `run.json`. The coordinator polled it for 90+ minutes and
    /// was on course for four hours; with `max_parallel: 2`, two such units
    /// held both slots and the workflow silently stopped progressing.
    ///
    /// Paused virtual clock, so the whole budget resolves instantly and the
    /// elapsed VIRTUAL time is an exact assertion about which deadline fired.
    #[tokio::test(start_paused = true)]
    async fn never_observed_run_fails_at_the_startup_deadline_not_the_wall_budget() {
        let mut fake = FakeConnector::completed_after_startup_delay(u32::MAX);
        fake.launch_stderr = Some("[error] save worker record: io rename ...: No such file");
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let t0 = tokio::time::Instant::now();
        let err = d
            .dispatch_unit(make_unit(), "h1")
            .await
            .unwrap_err()
            .to_string();
        let elapsed = t0.elapsed();

        // The load-bearing assertion: which deadline fired. The loop can only
        // overshoot by the interval it was sleeping when the deadline passed,
        // so allow one slow interval of slack — and nothing like four hours.
        assert!(
            elapsed >= POLL_MAX_STARTUP && elapsed < POLL_MAX_STARTUP + POLL_INTERVAL_SLOW * 2,
            "a never-observed run must give up at the {}s startup deadline, \
             not the {}s wall budget; gave up after {}s",
            POLL_MAX_STARTUP.as_secs(),
            POLL_MAX_WALL.as_secs(),
            elapsed.as_secs()
        );

        // The operator must be told the cause, not just that time ran out.
        assert!(err.contains("never registered"), "{err}");
        assert!(
            err.contains("WITHOUT EVER OBSERVING THE RUN"),
            "the error must say plainly that the run was never observed: {err}"
        );
        // The underlying `get_run` error — the thing that actually explains it.
        assert!(
            err.contains("unknown run"),
            "the error must carry the underlying get_run error: {err}"
        );
        assert!(
            err.contains("launch log"),
            "the error must point at the operator's next move: {err}"
        );
        // And the remote process's own stderr when the connector kept it.
        assert!(
            err.contains("save worker record"),
            "the remote launch stderr must reach the operator: {err}"
        );
    }

    /// A REALISTIC slow startup is still won, not cut off — the #645
    /// regression must not come back through the new deadline.
    ///
    /// 66 failing polls is ~60 s of virtual time under `poll_interval_for`
    /// (59 fast polls = 29.5 s, then 5 s each), which is the measured cost of
    /// staging a ~50 MB workspace over SSH before the remote `rupu` starts.
    /// That is comfortably inside [`POLL_MAX_STARTUP`] — the whole point of
    /// choosing five minutes rather than the 60 s the pre-#649 bound gave.
    #[tokio::test(start_paused = true)]
    async fn run_observed_after_a_realistic_startup_delay_still_completes() {
        let conn = Arc::new(FakeConnector::completed_after_startup_delay(66));
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);

        let t0 = tokio::time::Instant::now();
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        let elapsed = t0.elapsed();

        assert!(
            out.success,
            "a run that registers after a realistic staging delay must complete"
        );
        assert_eq!(out.output, "fake-out");
        assert!(
            elapsed < POLL_MAX_STARTUP,
            "sanity: this delay must sit inside the startup deadline, took {}s",
            elapsed.as_secs()
        );
    }

    /// Once the run HAS been observed, the full [`POLL_MAX_WALL`] budget
    /// governs — the startup deadline must never shorten a run that is
    /// demonstrably alive (#649).
    ///
    /// The fake first loses the startup race for 5 polls, then reports
    /// `running` for 400 more — ~29 minutes of virtual time, far past
    /// [`POLL_MAX_STARTUP`] — before completing. If the startup deadline
    /// leaked into the observed path this would fail instead of completing.
    #[tokio::test(start_paused = true)]
    async fn observed_long_run_keeps_the_full_wall_clock_budget() {
        let mut fake = FakeConnector::completed_after_startup_delay(5);
        fake.non_terminal_polls = std::sync::atomic::AtomicU32::new(400);
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);

        let t0 = tokio::time::Instant::now();
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        let elapsed = t0.elapsed();

        assert!(
            out.success,
            "an observed long-running placed run must complete, not time out"
        );
        assert_eq!(out.output, "fake-out");
        assert!(
            elapsed > POLL_MAX_STARTUP,
            "this run must outlive the startup deadline for the test to mean \
             anything; it only took {}s",
            elapsed.as_secs()
        );
        assert!(elapsed < POLL_MAX_WALL, "and stay inside the wall budget");
    }

    // ── Startup deadline must key on STARTING, not on being observable ───────
    //
    // The three tests above were all written against `observed` — "`get_run`
    // succeeded at least once" — as the proxy for "the run started". That
    // proxy is false for the only kind of run this dispatcher ever launches.
    // `dispatch_unit` calls `launch_agent`, and a standalone
    // `rupu run <agent>` writes `run.json` only after the agent task has
    // finished (`cmd/run.rs`), so a placed agent run is invisible to
    // `get_run` from launch until completion. "Never observed" is therefore
    // the NORMAL state of a healthy placed run for its whole duration, and
    // bounding it with a five-minute startup deadline abandoned live work:
    // measured in production, an `ariadne-network-pathfinder` unit was cut
    // off at five minutes with its process alive, its scanner still running
    // and 184 result lines already on disk.

    /// A placed run that `get_run` cannot see for FAR longer than
    /// [`POLL_MAX_STARTUP`], but which the host reports as started, must run
    /// to completion under the wall budget — the startup deadline must not
    /// touch it.
    ///
    /// 300 failing polls is ~20 minutes of virtual time under
    /// `poll_interval_for` (59 fast polls = 29.5 s, then 5 s each): four
    /// times the startup deadline, and nothing like the wall budget. Against
    /// a dispatcher that still keys the deadline on `get_run` this fails at
    /// five minutes with "never registered".
    #[tokio::test(start_paused = true)]
    async fn alive_run_that_get_run_cannot_see_is_not_abandoned_at_the_startup_deadline() {
        let conn = Arc::new(FakeConnector::alive_but_unobservable_for(300));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let t0 = tokio::time::Instant::now();
        let out = d
            .dispatch_unit(make_unit(), "h1")
            .await
            .expect("a run the host says is alive must not be abandoned");
        let elapsed = t0.elapsed();

        assert!(out.success);
        assert_eq!(out.output, "fake-out");
        // The load-bearing assertion: it outlived the startup deadline. If the
        // deadline still governed, the dispatch would have errored instead.
        assert!(
            elapsed > POLL_MAX_STARTUP,
            "this run must outlive the startup deadline for the test to mean \
             anything; it only took {}s",
            elapsed.as_secs()
        );
        assert!(elapsed < POLL_MAX_WALL, "and stay inside the wall budget");
        // …and it stayed alive because the dispatcher ASKED, not by accident.
        assert!(
            conn.calls.lock().unwrap().contains(&"run_start_evidence"),
            "the dispatcher must ask the host whether the run started"
        );
    }

    /// A transport that cannot answer the start question at all (the
    /// `HostConnector` default, `Unknown`) keeps the #655 behaviour exactly:
    /// the startup deadline still fires, and the error still names the
    /// underlying cause. `Unknown` must never be read as "it started".
    #[tokio::test(start_paused = true)]
    async fn transport_with_no_start_probe_still_fails_at_the_startup_deadline() {
        let conn = Arc::new(FakeConnector::with_unknown_evidence(u32::MAX));
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);

        let t0 = tokio::time::Instant::now();
        let err = d
            .dispatch_unit(make_unit(), "h1")
            .await
            .unwrap_err()
            .to_string();
        let elapsed = t0.elapsed();

        assert!(
            elapsed >= POLL_MAX_STARTUP && elapsed < POLL_MAX_STARTUP + POLL_INTERVAL_SLOW * 2,
            "an unprobeable run must still give up at the {}s startup \
             deadline; gave up after {}s",
            POLL_MAX_STARTUP.as_secs(),
            elapsed.as_secs()
        );
        assert!(err.contains("never registered"), "{err}");
        assert!(err.contains("unknown run"), "{err}");
        // …but it must not be reported as a confirmed dead launch, because
        // nothing confirmed it.
        assert!(
            err.contains("could not answer whether the run started"),
            "an Unknown probe must be reported as unknown, not as proof: {err}"
        );
    }

    /// When the host IS asked and answers "no trace of this run", the error
    /// says so — that is the positive evidence that separates a dead launch
    /// from a run this dispatcher merely cannot see, and it sits alongside
    /// the launch stderr the operator needs.
    #[tokio::test(start_paused = true)]
    async fn no_trace_answer_is_named_in_the_never_started_error() {
        let mut fake = FakeConnector::completed_after_startup_delay(u32::MAX);
        fake.launch_stderr = Some("[error] save worker record: io rename ...: No such file");
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);

        let err = d
            .dispatch_unit(make_unit(), "h1")
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("reported no trace of this run"),
            "the host's own answer must reach the operator: {err}"
        );
        assert!(err.contains("save worker record"), "{err}");
    }

    /// The probe must cost nothing on the happy path: a run that registers
    /// promptly is never probed at all.
    #[tokio::test(start_paused = true)]
    async fn a_promptly_registered_run_is_never_probed() {
        let conn = Arc::new(FakeConnector::completed_after_startup_delay(5));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );

        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(out.success);
        let calls = conn.calls.lock().unwrap().clone();
        assert!(
            !calls.contains(&"run_start_evidence"),
            "a run that registers inside the first probe interval must not \
             cost an extra round trip: {calls:?}"
        );
    }

    #[tokio::test]
    async fn dispatch_passes_the_units_run_id_to_launch_agent() {
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            PathBuf::from("/g"),
            None,
        );
        let mut unit = make_unit();
        unit.run_id = "run_01UNITID".into();
        d.dispatch_unit(unit, "h1").await.unwrap();
        assert_eq!(
            conn.launched
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|r| r.run_id.as_deref()),
            Some("run_01UNITID")
        );
    }

    #[tokio::test]
    async fn dispatch_passes_the_units_findings_profile_to_launch_agent() {
        for profile in [
            Some(rupu_coverage::FindingProfile::Summary),
            Some(rupu_coverage::FindingProfile::Full),
            None,
        ] {
            let conn = Arc::new(FakeConnector::completed());
            let d = FleetUnitDispatcher::from_connector(
                Arc::clone(&conn) as Arc<dyn HostConnector>,
                PathBuf::from("/g"),
                None,
            );
            let mut unit = make_unit();
            unit.findings_profile = profile;
            d.dispatch_unit(unit, "h1").await.unwrap();
            let launched = conn.launched.lock().unwrap().clone().expect("launched");
            assert_eq!(launched.findings_profile, profile);
        }
    }

    #[tokio::test]
    async fn dispatch_passes_the_units_engagement_to_launch_agent() {
        for ids in [vec!["network".to_string(), "web".to_string()], vec![]] {
            let conn = Arc::new(FakeConnector::completed());
            let d = FleetUnitDispatcher::from_connector(
                Arc::clone(&conn) as Arc<dyn HostConnector>,
                PathBuf::from("/g"),
                None,
            );
            let mut unit = make_unit();
            unit.engagement_profiles = ids.clone();
            d.dispatch_unit(unit, "h1").await.unwrap();
            let launched = conn.launched.lock().unwrap().clone().expect("launched");
            assert_eq!(launched.engagement_profiles, ids);
        }
    }

    #[tokio::test]
    async fn dispatch_passes_the_units_messaging_to_launch_agent() {
        use rupu_runtime::argv::LaunchMessaging;
        use rupu_tools::MessagingSwitch;
        for (switch, want) in [
            (MessagingSwitch::Off, LaunchMessaging::Off),
            (
                MessagingSwitch::Tools(vec!["msg.send"]),
                LaunchMessaging::Tools(vec!["msg.send".into()]),
            ),
            (MessagingSwitch::Default, LaunchMessaging::Default),
        ] {
            let conn = Arc::new(FakeConnector::completed());
            let d = FleetUnitDispatcher::from_connector(
                Arc::clone(&conn) as Arc<dyn HostConnector>,
                PathBuf::from("/g"),
                None,
            );
            let mut unit = make_unit();
            unit.messaging = switch;
            d.dispatch_unit(unit, "h1").await.unwrap();
            let launched = conn.launched.lock().unwrap().clone().expect("launched");
            assert_eq!(launched.messaging, want);
        }
    }

    /// With nothing shipped, the step's entries reach the host as given: the
    /// host resolves them against its own layers.
    #[tokio::test]
    async fn dispatch_passes_the_units_skills_to_launch_agent() {
        // Installed where the coordinator resolves them, as a step's skills
        // must be (an uninstalled one fails the unit before launch).
        let g = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_skill(&g.path().join("skills"), "pdf");
        write_skill(&g.path().join("skills"), "house-style");
        write_skill(&root.path().join(".rupu/skills"), "notes");
        for (skills, preload) in [
            (
                vec!["pdf".to_string(), "project:notes".to_string()],
                vec!["house-style".to_string()],
            ),
            (vec![], vec![]),
        ] {
            let conn = Arc::new(FakeConnector::completed());
            let d = FleetUnitDispatcher::from_connector(
                Arc::clone(&conn) as Arc<dyn HostConnector>,
                g.path().to_path_buf(),
                Some(root.path().to_path_buf()),
            );
            let mut unit = make_unit();
            unit.skills = skills.clone();
            unit.preload_skills = preload.clone();
            d.dispatch_unit(unit, "h1").await.unwrap();
            let launched = conn.launched.lock().unwrap().clone().expect("launched");
            assert_eq!(launched.skills, skills);
            assert_eq!(launched.preload_skills, preload);
        }
    }

    #[tokio::test]
    async fn dispatch_passes_the_units_mode_to_launch_agent() {
        use rupu_tools::PermissionMode;
        for (mode, expected) in [
            (Some(PermissionMode::Readonly), Some("readonly")),
            (Some(PermissionMode::Bypass), Some("bypass")),
            (None, None),
        ] {
            let conn = Arc::new(FakeConnector::completed());
            let d = FleetUnitDispatcher::from_connector(
                Arc::clone(&conn) as Arc<dyn HostConnector>,
                PathBuf::from("/g"),
                None,
            );
            let mut unit = make_unit();
            unit.mode = mode;
            d.dispatch_unit(unit, "h1").await.unwrap();
            let launched = conn.launched.lock().unwrap().clone().expect("launched");
            assert_eq!(launched.mode.as_deref(), expected);
        }
    }

    #[test]
    fn unit_transcript_path_is_the_mirror_layout_for_hosts_that_honour_the_run_id() {
        let conn = Arc::new(FakeConnector::completed()); // honours_supplied_run_id → true
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        assert_eq!(
            d.unit_transcript_path("h1", "run_01X"),
            Some(PathBuf::from("/g/transcripts/run_01X.jsonl"))
        );
    }

    #[test]
    fn unit_transcript_path_is_unknown_for_hosts_that_mint_their_own_run_id() {
        // `UnreachableConnector` is a unit struct that keeps the trait's
        // defaults: it mints its own id (like an HTTP host predating
        // `run.supplied_run_id`) and has no mirror here — no path either way.
        let conn = Arc::new(UnreachableConnector);
        let d = FleetUnitDispatcher::from_connector(conn, PathBuf::from("/g"), None);
        assert_eq!(d.unit_transcript_path("h1", "run_01X"), None);
    }

    // ── Shipping a unit's skills ──────────────────────────────────────────────

    fn write_skill(skills_dir: &Path, name: &str) {
        let d = skills_dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: The {name} skill.\n---\nbody\n"),
        )
        .unwrap();
    }

    fn write_agent(rupu_dir: &Path, name: &str, frontmatter: &str) {
        std::fs::create_dir_all(rupu_dir.join("agents")).unwrap();
        std::fs::write(
            rupu_dir.join("agents").join(format!("{name}.md")),
            format!("---\nname: {name}\n{frontmatter}---\nprompt\n"),
        )
        .unwrap();
    }

    /// A coordinator global dir holding `pdf` and `notes`, and (when
    /// `with_agent`) the unit's agent `a` granting `pdf`.
    fn coordinator(with_agent: bool) -> tempfile::TempDir {
        let g = tempfile::tempdir().unwrap();
        write_skill(&g.path().join("skills"), "pdf");
        write_skill(&g.path().join("skills"), "notes");
        if with_agent {
            write_agent(g.path(), "a", "skills: [pdf]\n");
        }
        g
    }

    fn unit_with_skills(skills: &[&str]) -> UnitDispatch {
        let mut unit = make_unit();
        unit.skills = skills.iter().map(ToString::to_string).collect();
        unit
    }

    fn manifest() -> rupu_skills::ship::SkillBundleManifest {
        rupu_skills::ship::SkillBundleManifest {
            version: rupu_skills::ship::SkillBundleManifest::VERSION,
            skills: vec![rupu_skills::ship::ShippedSkillRef {
                layer: rupu_skills::Layer::Global,
                name: "pdf".into(),
                content_hash: "0".repeat(64),
            }],
        }
    }

    fn shipping(answer: ShipScript) -> Arc<FakeConnector> {
        let mut c = FakeConnector::completed();
        c.ship = answer;
        Arc::new(c)
    }

    fn the_provider_message(e: &RunError) -> &str {
        match e {
            RunError::Provider(m) => m,
            other => panic!("expected a provider error, got {other:?}"),
        }
    }

    /// The agent's own skills and the step's are resolved on the coordinator
    /// and shipped; the launch carries the manifest the host confirmed.
    #[tokio::test]
    async fn a_units_agent_and_step_skills_ship_and_the_launch_carries_the_manifest() {
        let g = coordinator(true);
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::Shipped(manifest()),
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let out = d
            .dispatch_unit(unit_with_skills(&["notes"]), "h")
            .await
            .unwrap();
        assert_eq!(
            *conn.shipped.lock().unwrap(),
            vec![vec!["notes".to_string(), "pdf".to_string()]]
        );
        let launched = conn.launched.lock().unwrap().clone().expect("launched");
        assert_eq!(launched.skill_bundle, Some(manifest()));
        assert_eq!(launched.skills, vec!["global:notes".to_string()]);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        let calls = conn.calls.lock().unwrap().clone();
        let at = |c: &str| calls.iter().position(|x| *x == c).unwrap();
        assert!(at("ship_skills") < at("launch_agent"), "{calls:?}");
    }

    /// The step's skill entries as the launch with a shipped bundle carries
    /// them, for a coordinator with `global` and the root `project` dirs.
    async fn shipped_step_entries(
        g: &Path,
        root: Option<&Path>,
        skills: &[&str],
        preload: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::Shipped(manifest()),
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.to_path_buf(),
            root.map(Path::to_path_buf),
        );
        let mut unit = unit_with_skills(skills);
        unit.preload_skills = preload.iter().map(ToString::to_string).collect();
        d.dispatch_unit(unit, "h").await.unwrap();
        let launched = conn.launched.lock().unwrap().clone().expect("launched");
        assert_eq!(launched.skill_bundle, Some(manifest()));
        (launched.skills, launched.preload_skills)
    }

    /// S9 on the host: a bare name the coordinator bound in one layer goes as
    /// that layer's entry, so a host holding the name in both layers runs the
    /// shipped skill instead of failing on an ambiguous bare name.
    #[tokio::test]
    async fn a_shipped_units_bare_step_entries_go_layer_qualified() {
        let g = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_skill(&g.path().join("skills"), "house-style");
        write_skill(&root.path().join(".rupu/skills"), "notes");
        assert_eq!(
            shipped_step_entries(g.path(), Some(root.path()), &["notes"], &["house-style"]).await,
            (
                vec!["project:notes".to_string()],
                vec!["global:house-style".to_string()]
            )
        );
    }

    /// `*` goes as the global skills it bound on the coordinator.
    #[tokio::test]
    async fn a_shipped_units_star_goes_as_the_globals_it_bound() {
        let g = coordinator(false);
        assert_eq!(
            shipped_step_entries(g.path(), None, &["*"], &[]).await,
            (
                vec!["global:notes".to_string(), "global:pdf".to_string()],
                vec![]
            )
        );
    }

    /// A skill the agent preloads and the step only grants goes as the
    /// step's grant: the step's set is its own, not the union's.
    #[tokio::test]
    async fn a_shipped_units_step_entries_are_the_steps_own() {
        let g = coordinator(false);
        write_agent(g.path(), "a", "preloadSkills: [pdf]\nskills: [notes]\n");
        assert_eq!(
            shipped_step_entries(g.path(), None, &["pdf", "notes"], &[]).await,
            (
                vec!["global:notes".to_string(), "global:pdf".to_string()],
                vec![]
            )
        );
    }

    /// The project layer is the workflow root's `.rupu/`: its agent and its
    /// skills are what ship.
    #[tokio::test]
    async fn a_project_agent_and_project_skills_ship_from_the_roots_rupu_dir() {
        let g = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join(".rupu");
        write_skill(&project.join("skills"), "proj");
        write_agent(&project, "a", "preloadSkills: [\"project:proj\"]\n");
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::Shipped(manifest()),
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            Some(root.path().to_path_buf()),
        );
        d.dispatch_unit(make_unit(), "h").await.unwrap();
        assert_eq!(
            *conn.shipped.lock().unwrap(),
            vec![vec!["proj".to_string()]]
        );
    }

    /// P5: a host that can't take shipped skills runs the unit by name with
    /// its installed copies, and the run is told so.
    #[tokio::test]
    async fn a_host_that_cant_take_shipped_skills_launches_by_name_with_a_warning() {
        let g = coordinator(true);
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::Unsupported(
                "host h: does not take shipped skills".into(),
            ),
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let out = d
            .dispatch_unit(unit_with_skills(&["notes"]), "h")
            .await
            .unwrap();
        let launched = conn.launched.lock().unwrap().clone().expect("launched");
        assert_eq!(launched.skill_bundle, None);
        assert_eq!(launched.skills, vec!["notes".to_string()]);
        assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
        assert!(
            out.warnings[0].starts_with("host h: "),
            "{:?}",
            out.warnings
        );
        assert_eq!(
            out.warnings[0].matches("host h: ").count(),
            1,
            "never prefixed twice: {:?}",
            out.warnings
        );
    }

    /// P5: every transport's downgrade reaches the run as the same warning —
    /// led by the host id, ending with the host's installed skills — whatever
    /// text the connector gave.
    #[tokio::test]
    async fn every_transports_downgrade_warns_the_same_way() {
        async fn warnings(conn: Arc<dyn HostConnector>, g: &Path) -> Vec<String> {
            let d = FleetUnitDispatcher::from_connector(conn, g.to_path_buf(), None);
            match d.dispatch_unit(unit_with_skills(&["notes"]), "h").await {
                Ok(out) => out.warnings,
                Err(failure) => failure.warnings,
            }
        }
        let g = coordinator(false);
        let server = httpmock::MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("GET").path("/api/host/info");
            then.status(200).json_body(serde_json::json!({
                "version": "0.95.0",
                "capabilities": {"backends": [], "scm_hosts": [], "permission_modes": []},
                "features": ["agent.skills"],
            }));
        });
        let http = Arc::new(rupu_cp::host::http::HttpHostConnector::new(
            server.base_url(),
            None,
        ));
        let store_dir = tempfile::tempdir().unwrap();
        let run_store = Arc::new(rupu_orchestrator::runs::RunStore::new(
            store_dir.path().join("runs"),
        ));
        // An older node is connected (it takes skills by name, not bundles);
        // the receiver stays alive so the launch can send its frames.
        let registry = Arc::new(rupu_cp::node::registry::NodeRegistry::new());
        let (node_tx, _node_rx) = tokio::sync::mpsc::channel(16);
        let _node_conn = registry.register_with_hello(
            "h",
            node_tx,
            vec!["agent.skills".to_string()],
            Some("0.0.1-test".into()),
        );
        let tunnel = Arc::new(rupu_cp::host::tunnel::TunnelHostConnector::new(
            "h",
            Arc::clone(&registry),
            Arc::new(rupu_cp::node::mirror::NodeMirror::new(Arc::clone(
                &run_store,
            ))),
            run_store,
            Arc::new(rupu_cp::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        ));
        for (transport, conn) in [
            ("http", http as Arc<dyn HostConnector>),
            ("tunnel", tunnel as Arc<dyn HostConnector>),
        ] {
            let w = warnings(conn, g.path()).await;
            assert_eq!(w.len(), 1, "{transport}: {w:?}");
            assert!(w[0].starts_with("host h: "), "{transport}: {w:?}");
            assert!(
                w[0].ends_with("; the unit uses that host's installed skills"),
                "{transport}: {w:?}"
            );
            assert_eq!(
                w[0].matches("installed skills").count(),
                1,
                "{transport}: {w:?}"
            );
        }
    }

    /// P1: with no copy of the unit's agent, only the step's skills ship.
    #[tokio::test]
    async fn without_the_units_agent_only_the_steps_skills_ship() {
        let g = coordinator(false);
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::Shipped(manifest()),
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        d.dispatch_unit(unit_with_skills(&["notes"]), "h")
            .await
            .unwrap();
        assert_eq!(
            *conn.shipped.lock().unwrap(),
            vec![vec!["notes".to_string()]]
        );
    }

    /// A unit with no skills asks the host nothing and launches without a
    /// bundle.
    #[tokio::test]
    async fn a_unit_without_skills_ships_nothing() {
        let g = tempfile::tempdir().unwrap();
        write_agent(g.path(), "a", "");
        let conn = shipping(ShipScript::Unreachable("must not be asked"));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        d.dispatch_unit(make_unit(), "h").await.unwrap();
        assert!(conn.shipped.lock().unwrap().is_empty());
        let launched = conn.launched.lock().unwrap().clone().expect("launched");
        assert_eq!(launched.skill_bundle, None);
    }

    /// A step skill the coordinator doesn't have fails the unit before
    /// launch, as a local run would, naming the host and the skill.
    #[tokio::test]
    async fn a_step_skill_missing_on_the_coordinator_fails_before_launch() {
        let g = coordinator(true);
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::Shipped(manifest()),
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let err = d
            .dispatch_unit(unit_with_skills(&["ghost"]), "h")
            .await
            .unwrap_err();
        let msg = the_provider_message(&err.error);
        assert!(msg.starts_with("host h: "), "{msg}");
        assert!(msg.contains("ghost"), "{msg}");
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        assert!(conn.launched.lock().unwrap().is_none(), "no launch");
        assert!(conn.shipped.lock().unwrap().is_empty(), "nothing shipped");
    }

    /// A transfer that fails is a launch failure, never a fallback to the
    /// host's installed copies.
    #[tokio::test]
    async fn a_failed_transfer_fails_the_unit_before_launch() {
        let g = coordinator(true);
        let conn = shipping(ShipScript::Unreachable("pipe broke"));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let err = d.dispatch_unit(make_unit(), "h").await.unwrap_err();
        let msg = the_provider_message(&err.error);
        assert!(msg.starts_with("host h: "), "{msg}");
        assert!(msg.contains("pipe broke"), "{msg}");
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        assert!(conn.launched.lock().unwrap().is_none(), "no launch");
    }

    /// An `Err(Unsupported)` from the transfer (say, no `rupu` on the host)
    /// is a failed launch, not the P5 downgrade.
    #[tokio::test]
    async fn an_unsupported_error_from_the_transfer_fails_the_unit_before_launch() {
        let g = coordinator(true);
        let conn = shipping(ShipScript::Unsupported("rupu not found"));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let err = d.dispatch_unit(make_unit(), "h").await.unwrap_err();
        let msg = the_provider_message(&err.error);
        assert!(msg.starts_with("host h: "), "{msg}");
        assert!(msg.contains("rupu not found"), "{msg}");
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        assert!(err.warnings.is_empty(), "{:?}", err.warnings);
        assert!(conn.launched.lock().unwrap().is_none(), "no launch");
    }

    /// A host that needs nothing shipped (`host: local`) launches without a
    /// manifest, the step's entries as given.
    #[tokio::test]
    async fn a_not_needed_answer_launches_without_a_bundle() {
        let g = coordinator(true);
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::NotNeeded,
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let out = d
            .dispatch_unit(unit_with_skills(&["notes"]), "h")
            .await
            .unwrap();
        assert_eq!(conn.shipped.lock().unwrap().len(), 1, "it was asked");
        let launched = conn.launched.lock().unwrap().clone().expect("launched");
        assert_eq!(launched.skill_bundle, None);
        assert_eq!(launched.skills, vec!["notes".to_string()]);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    const BROKEN_AGENT: &str = "---\nname: [not a name\n---\n";

    /// An unrelated agent file the coordinator can't parse changes nothing
    /// for a unit: no warning, a normal launch.
    #[tokio::test]
    async fn an_unrelated_broken_agent_file_leaves_a_unit_alone() {
        for with_agent in [true, false] {
            let g = tempfile::tempdir().unwrap();
            if with_agent {
                write_agent(g.path(), "a", "");
            }
            std::fs::create_dir_all(g.path().join("agents")).unwrap();
            std::fs::write(g.path().join("agents/x.md"), BROKEN_AGENT).unwrap();
            let conn = shipping(ShipScript::Unreachable("must not be asked"));
            let d = FleetUnitDispatcher::from_connector(
                Arc::clone(&conn) as Arc<dyn HostConnector>,
                g.path().to_path_buf(),
                None,
            );
            let out = d.dispatch_unit(make_unit(), "h").await.unwrap();
            assert!(out.warnings.is_empty(), "{:?}", out.warnings);
            assert!(conn.shipped.lock().unwrap().is_empty());
            assert!(conn.launched.lock().unwrap().is_some(), "launched");
        }
    }

    /// The unit's own agent file being unreadable is a warning naming that
    /// file; the step's skills still ship.
    #[tokio::test]
    async fn the_units_own_broken_agent_file_is_a_warning_naming_it() {
        let g = coordinator(false);
        std::fs::create_dir_all(g.path().join("agents")).unwrap();
        let own = g.path().join("agents/a.md");
        std::fs::write(&own, BROKEN_AGENT).unwrap();
        let conn = shipping(ShipScript::Answer(
            rupu_cp::host::skill_ship::ShipOutcome::Shipped(manifest()),
        ));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let out = d
            .dispatch_unit(unit_with_skills(&["notes"]), "h")
            .await
            .unwrap();
        assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
        assert!(
            out.warnings[0].starts_with("host h: "),
            "{:?}",
            out.warnings
        );
        assert!(
            out.warnings[0].contains(&own.display().to_string()),
            "{:?}",
            out.warnings
        );
        assert_eq!(
            *conn.shipped.lock().unwrap(),
            vec![vec!["notes".to_string()]]
        );
    }

    /// A launch failure names the host exactly once.
    #[tokio::test]
    async fn a_launch_failure_is_prefixed_with_the_host_once() {
        let mut c = FakeConnector::completed();
        c.launch_error = Some("boom");
        let d = FleetUnitDispatcher::from_connector(Arc::new(c), PathBuf::from("/g"), None);
        let err = d.dispatch_unit(make_unit(), "h").await.unwrap_err();
        let msg = the_provider_message(&err.error);
        assert!(msg.starts_with("host h: "), "{msg}");
        assert!(msg.ends_with("boom"), "{msg}");
        assert_eq!(msg.matches("host h: ").count(), 1, "{msg}");
    }

    /// A remote run that failed names its host in the unit's error.
    #[tokio::test]
    async fn a_failed_remote_runs_error_names_the_host() {
        let d = FleetUnitDispatcher::from_connector(
            Arc::new(FakeConnector::failed()),
            PathBuf::from("/g"),
            None,
        );
        let out = d.dispatch_unit(make_unit(), "h").await.unwrap();
        assert_eq!(out.error.as_deref(), Some("host h: boom"));
    }

    // ── Netflow collection (spec 2026-10-14 §N3) ──────────────────────────────
    //
    // After every post-launch outcome the dispatcher asks the connector to
    // land the unit's netflow and reads the landing record; what is missing
    // becomes a warning the runner emits as a `StepWarning`. The host prefix
    // is added by `prefix_host`, like every other placed-unit warning.

    fn netflow_warnings(warnings: &[String]) -> Vec<&String> {
        warnings.iter().filter(|w| w.contains("netflow")).collect()
    }

    fn landing_record(
        status: rupu_netflow::land::LandingStatus,
        reason: Option<&str>,
    ) -> rupu_netflow::land::LandingRecord {
        rupu_netflow::land::LandingRecord {
            v: 1,
            host: "h1".into(),
            status,
            reason: reason.map(str::to_string),
            ledgers: vec!["run_x".into()],
            at: chrono::Utc::now(),
            bytes: 0,
        }
    }

    #[tokio::test]
    async fn a_complete_landing_adds_no_warning() {
        let g = tempfile::tempdir().unwrap();
        let mut fake = FakeConnector::completed();
        fake.netflow = Some(rupu_cp::host::connector::NetflowLanding::ByMirror);
        fake.netflow_record = Some(landing_record(
            rupu_netflow::land::LandingStatus::Complete,
            None,
        ));
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(out.success);
        assert!(
            netflow_warnings(&out.warnings).is_empty(),
            "{:?}",
            out.warnings
        );
        // Asked once, after the run was seen terminal — and after the mirror
        // was joined, since a mirroring transport lands from its mirror.
        assert_eq!(*conn.netflow_calls.lock().unwrap(), vec![true]);
        let calls = conn.calls.lock().unwrap();
        let mirror = calls.iter().position(|c| *c == "await_run_mirror").unwrap();
        let land = calls.iter().position(|c| *c == "land_run_netflow").unwrap();
        assert!(mirror < land, "{calls:?}");
    }

    #[tokio::test]
    async fn an_unavailable_landing_is_a_step_warning() {
        let g = tempfile::tempdir().unwrap();
        let mut fake = FakeConnector::completed();
        fake.netflow = Some(rupu_cp::host::connector::NetflowLanding::ByMirror);
        fake.netflow_record = Some(landing_record(
            rupu_netflow::land::LandingStatus::Unavailable,
            Some("the host did not stream its netflow"),
        ));
        // The record lives under the coordinator store's root, which the
        // production wiring sets (`build_dispatcher_if_needed`), not under
        // `<global>/runs`.
        let store = tempfile::tempdir().unwrap();
        let d = FleetUnitDispatcher::from_connector(Arc::new(fake), g.path().to_path_buf(), None)
            .with_runs_root(store.path().to_path_buf());
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(out.success, "a netflow gap never fails the unit");
        let w = netflow_warnings(&out.warnings);
        assert_eq!(w.len(), 1, "{:?}", out.warnings);
        assert_eq!(
            w[0],
            "host h1: netflow from this unit was not collected: the host did not stream its netflow"
        );
        assert!(rupu_netflow::land::landing_record_path(store.path(), "run_x").exists());
        assert!(!g.path().join("runs").exists());
    }

    #[tokio::test]
    async fn a_partial_landing_warns_that_it_may_be_incomplete() {
        let g = tempfile::tempdir().unwrap();
        let mut fake = FakeConnector::failed();
        fake.netflow = Some(rupu_cp::host::connector::NetflowLanding::ByMirror);
        fake.netflow_record = Some(landing_record(
            rupu_netflow::land::LandingStatus::Partial,
            Some("2 malformed netflow stream line(s) skipped"),
        ));
        let d = FleetUnitDispatcher::from_connector(Arc::new(fake), g.path().to_path_buf(), None);
        // A failed unit's netflow is still collected, and still warned about.
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(!out.success);
        let w = netflow_warnings(&out.warnings);
        assert_eq!(w.len(), 1, "{:?}", out.warnings);
        assert_eq!(
            w[0],
            "host h1: netflow from this unit may be incomplete: 2 malformed netflow stream \
             line(s) skipped"
        );
    }

    #[tokio::test]
    async fn a_mirrored_unit_with_no_record_yet_is_a_warning() {
        let g = tempfile::tempdir().unwrap();
        let mut fake = FakeConnector::completed();
        fake.netflow = Some(rupu_cp::host::connector::NetflowLanding::ByMirror);
        let d = FleetUnitDispatcher::from_connector(Arc::new(fake), g.path().to_path_buf(), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        let w = netflow_warnings(&out.warnings);
        assert_eq!(w.len(), 1, "{:?}", out.warnings);
        assert_eq!(
            w[0],
            "host h1: netflow from this unit was not collected yet"
        );
    }

    #[tokio::test]
    async fn a_failed_landing_call_is_a_warning() {
        let g = tempfile::tempdir().unwrap();
        let mut fake = FakeConnector::completed();
        fake.netflow_fails = true;
        let d = FleetUnitDispatcher::from_connector(Arc::new(fake), g.path().to_path_buf(), None);
        let out = d.dispatch_unit(make_unit(), "h1").await.unwrap();
        assert!(out.success, "a netflow gap never fails the unit");
        let w = netflow_warnings(&out.warnings);
        assert_eq!(w.len(), 1, "{:?}", out.warnings);
        assert!(
            w[0].starts_with("host h1: netflow from this unit was not collected: "),
            "{:?}",
            w[0]
        );
        assert!(w[0].contains("down"), "{:?}", w[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_poll_timeout_asks_for_a_snapshot_landing() {
        let g = tempfile::tempdir().unwrap();
        let conn = Arc::new(StageOkPollNeverTerminalConnector::new("/stage/nf"));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert!(err.error.to_string().contains("timed out"));
        assert_eq!(
            *conn.netflow_terminal.lock().unwrap(),
            Some(false),
            "a wall timeout is a snapshot read: the unit may still be running"
        );
        let w = netflow_warnings(&err.warnings);
        assert_eq!(w.len(), 1, "{:?}", err.warnings);
        assert_eq!(
            w[0],
            "host h1: netflow from this unit was not collected yet: the unit had not finished \
             when the coordinator stopped waiting"
        );
    }

    #[tokio::test]
    async fn a_poll_error_after_the_run_was_seen_asks_for_a_snapshot_landing() {
        let g = tempfile::tempdir().unwrap();
        let mut fake = FakeConnector::completed_after_non_terminal_polls(1);
        fake.poll_error_after_running = true;
        fake.netflow = Some(rupu_cp::host::connector::NetflowLanding::ByMirror);
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert_eq!(*conn.netflow_calls.lock().unwrap(), vec![false]);
        let w = netflow_warnings(&err.warnings);
        assert_eq!(w.len(), 1, "{:?}", err.warnings);
        assert!(w[0].contains("had not finished"), "{:?}", w[0]);
    }

    /// A run the host never showed has nothing to land, and saying so on top
    /// of "never started" would mislead: no landing call, no netflow warning.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_never_started_is_not_asked_for_netflow() {
        let g = tempfile::tempdir().unwrap();
        let mut fake = FakeConnector::completed_after_startup_delay(u32::MAX);
        fake.netflow = Some(rupu_cp::host::connector::NetflowLanding::ByMirror);
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert!(err.error.to_string().contains("never registered"));
        assert!(conn.netflow_calls.lock().unwrap().is_empty());
        assert!(
            netflow_warnings(&err.warnings).is_empty(),
            "{:?}",
            err.warnings
        );
    }

    #[tokio::test]
    async fn a_local_unit_never_warns() {
        let g = tempfile::tempdir().unwrap();
        // `netflow: None` ⇒ the connector answers `NotNeeded`, as local does.
        let conn = Arc::new(FakeConnector::completed());
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        );
        let out = d.dispatch_unit(make_unit(), "local").await.unwrap();
        assert_eq!(*conn.netflow_calls.lock().unwrap(), vec![true]);
        assert!(
            netflow_warnings(&out.warnings).is_empty(),
            "{:?}",
            out.warnings
        );
    }

    // ── A unit that never ran on its host ─────────────────────────────────────
    //
    // The runner names every placed attempt in the netflow roster before it
    // dispatches it. One that never starts on the host (a refused launch, a
    // skill shipment that failed, a run the host never showed) has no stream
    // to land and no mirror to land it, so without a record its roster line
    // would read "not collected yet" forever. The dispatcher records why.

    const NEVER_STARTED: &str = "the unit never started on the host";

    fn never_started_record(runs_root: &Path, run_id: &str) -> rupu_netflow::land::LandingRecord {
        rupu_netflow::land::read_landing_record(runs_root, run_id)
            .expect("a unit that never started has a landing record")
    }

    #[tokio::test]
    async fn a_launch_failure_records_why_no_netflow_landed() {
        let g = tempfile::tempdir().unwrap();
        let runs_root = g.path().join("runs");
        let d = FleetUnitDispatcher::from_connector(
            Arc::new(UnreachableConnector),
            g.path().to_path_buf(),
            None,
        )
        .with_runs_root(runs_root.clone());
        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        let rec = never_started_record(&runs_root, "r");
        assert_eq!(rec.status, rupu_netflow::land::LandingStatus::Unavailable);
        assert_eq!(rec.reason.as_deref(), Some(NEVER_STARTED));
        assert_eq!(rec.host, "h1");
        assert!(rec.ledgers.is_empty());
        // The error already says the unit never started; no second warning.
        assert!(
            netflow_warnings(&err.warnings).is_empty(),
            "{:?}",
            err.warnings
        );
    }

    #[tokio::test]
    async fn a_refused_skill_shipment_records_why_no_netflow_landed() {
        let g = coordinator(true);
        let runs_root = g.path().join("runs");
        let conn = shipping(ShipScript::Unreachable("pipe broke"));
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        )
        .with_runs_root(runs_root.clone());
        let err = d.dispatch_unit(make_unit(), "h").await.unwrap_err();
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        assert!(conn.launched.lock().unwrap().is_none(), "no launch");
        let rec = never_started_record(&runs_root, "r");
        assert_eq!(rec.status, rupu_netflow::land::LandingStatus::Unavailable);
        assert_eq!(rec.reason.as_deref(), Some(NEVER_STARTED));
        assert_eq!(rec.host, "h");
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_never_started_records_why_no_netflow_landed() {
        let g = tempfile::tempdir().unwrap();
        let runs_root = g.path().join("runs");
        let mut fake = FakeConnector::completed_after_startup_delay(u32::MAX);
        fake.netflow = Some(rupu_cp::host::connector::NetflowLanding::ByMirror);
        let conn = Arc::new(fake);
        let d = FleetUnitDispatcher::from_connector(
            Arc::clone(&conn) as Arc<dyn HostConnector>,
            g.path().to_path_buf(),
            None,
        )
        .with_runs_root(runs_root.clone());
        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert!(err.error.to_string().contains("never registered"));
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        // Nothing to land, so the connector is not asked; the record is the
        // dispatcher's own.
        assert!(conn.netflow_calls.lock().unwrap().is_empty());
        let rec = never_started_record(&runs_root, "r");
        assert_eq!(rec.status, rupu_netflow::land::LandingStatus::Unavailable);
        assert_eq!(rec.reason.as_deref(), Some(NEVER_STARTED));
    }

    /// The host may have run the unit after all (the dispatcher gave up on
    /// a start it could not see): a mirror landing that got there first, or
    /// turns up later, wins — the record is never downgraded.
    #[tokio::test]
    async fn a_never_started_record_does_not_downgrade_a_complete_landing() {
        let g = tempfile::tempdir().unwrap();
        let runs_root = g.path().join("runs");
        let path = rupu_netflow::land::landing_record_path(&runs_root, "r");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let complete = landing_record(rupu_netflow::land::LandingStatus::Complete, None);
        std::fs::write(&path, serde_json::to_vec(&complete).unwrap()).unwrap();
        let d = FleetUnitDispatcher::from_connector(
            Arc::new(UnreachableConnector),
            g.path().to_path_buf(),
            None,
        )
        .with_runs_root(runs_root.clone());
        let err = d.dispatch_unit(make_unit(), "h1").await.unwrap_err();
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        let rec = never_started_record(&runs_root, "r");
        assert_eq!(rec.status, rupu_netflow::land::LandingStatus::Complete);
        assert_eq!(rec.ledgers, vec!["run_x".to_string()]);
    }

    /// A local unit's ledgers are already here and it has no roster line, so
    /// there is nothing to explain.
    #[tokio::test]
    async fn a_local_unit_that_never_launched_records_nothing() {
        let g = tempfile::tempdir().unwrap();
        let runs_root = g.path().join("runs");
        let d = FleetUnitDispatcher::from_connector(
            Arc::new(UnreachableConnector),
            g.path().to_path_buf(),
            None,
        )
        .with_runs_root(runs_root.clone());
        let err = d.dispatch_unit(make_unit(), "local").await.unwrap_err();
        assert_eq!(err.coverage, UnitCoverage::NotLaunched);
        assert!(rupu_netflow::land::read_landing_record(&runs_root, "r").is_none());
        assert!(!runs_root.exists(), "no run directory is made for it");
    }

    #[test]
    fn prefix_host_adds_the_prefix_once() {
        assert_eq!(prefix_host("h", "boom"), "host h: boom");
        assert_eq!(prefix_host("h", "host h: boom"), "host h: boom");
        assert_eq!(prefix_host("h", "host h2: boom"), "host h: host h2: boom");
    }
}

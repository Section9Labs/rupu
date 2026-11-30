//! Bucket transport: dispatch/observe/control runs via the shared dead-drop bucket.
//!
//! The CP writes a job envelope (`jobs/<run_id>.json`) for each dispatched run;
//! a node agent polls `list_jobs`, claims one, and executes it.  Control messages
//! (cancel/approve/reject) are queued as `control/<run_id>/<seq:020>.json`
//! and read by the node agent during execution.  Observation delegates to the
//! shared `mirror_*` helpers — the same in-process [`NodeMirror`] / [`RunStore`]
//! that the tunnel connector uses.

use std::sync::Arc;

use rupu_orchestrator::runs::RunStore;
use rupu_runtime::services::operator::{MessagesView, OperatorSendReply, ViewQuery};
use ulid::Ulid;

use crate::{
    agent_launcher::AgentLaunchRequest,
    host::{
        bucket::{Bucket, BucketError, ControlEnvelope, WorkerInfo},
        connector::{
            blocking_host, mirror_get_run, mirror_list_runs, mirror_stream_run_events,
            read_transcript_file, spec_peer_codename, EventByteStream, HostCapabilities,
            HostConnector, HostConnectorError, HostInfo, OperatorMessageRequest, RunListQuery,
        },
        skill_ship::{self, ShipMemo, ShipOutcome, SkillBundle, Transfer},
    },
    launcher::LaunchRequest,
    node::{
        protocol::{
            messaging_capability, RunSpec, RunSpecKind, CAP_AGENT_ENGAGEMENT_PROFILE,
            CAP_AGENT_FINDINGS_PROFILE, CAP_AGENT_SKILLS, CAP_AGENT_SKILL_BUNDLE,
        },
        NodeMirror,
    },
    session_sender::SendMessageRequest,
    session_starter::SessionStartRequest,
};

// ── BucketHostConnector ───────────────────────────────────────────────────────

/// [`HostConnector`] backed by the bucket dead-drop transport.
///
/// Dispatches workflow/agent runs by writing a [`RunSpec`] job envelope into
/// the bucket; a node agent polls the bucket, claims the job, and executes it.
/// Control operations (cancel/approve/reject) are queued as [`ControlEnvelope`]
/// objects in the bucket's control prefix.  Observation reads back from the
/// shared [`NodeMirror`] / [`RunStore`], identical to the tunnel connector.
pub struct BucketHostConnector {
    host_id: String,
    bucket: Arc<dyn Bucket>,
    mirror: Arc<NodeMirror>,
    run_store: Arc<RunStore>,
    pricing: Arc<crate::customers::CustomerPricing>,
    ship_memo: ShipMemo,
}

impl BucketHostConnector {
    /// Construct a new connector.
    pub fn new(
        host_id: impl Into<String>,
        bucket: Arc<dyn Bucket>,
        mirror: Arc<NodeMirror>,
        run_store: Arc<RunStore>,
        pricing: Arc<crate::customers::CustomerPricing>,
    ) -> Self {
        Self {
            host_id: host_id.into(),
            bucket,
            mirror,
            run_store,
            pricing,
            ship_memo: ShipMemo::default(),
        }
    }

    /// Write a [`ControlEnvelope`] for `run_id` at the next available seq.
    ///
    /// Seq is derived from the current count of control messages — good enough
    /// for the CP-side write path since only the CP emits control envelopes.
    async fn put_control_envelope(
        &self,
        run_id: &str,
        envelope: ControlEnvelope,
    ) -> Result<(), HostConnectorError> {
        let existing = self
            .bucket
            .list_control(run_id)
            .await
            .map_err(bucket_err_to_unreachable)?;
        // Use max(existing_seq) + 1 rather than len() so two concurrent
        // put_control_envelope calls cannot race to the same seq number
        // (len() would give both N; the second put would silently overwrite).
        let seq = existing.iter().map(|(s, _)| *s + 1).max().unwrap_or(0);
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))?;
        self.bucket
            .put_control(run_id, seq, &bytes)
            .await
            .map_err(bucket_err_to_unreachable)?;
        Ok(())
    }
}

impl BucketHostConnector {
    /// Refuse unless the pull workers on this bucket have advertised
    /// `capability` in their [`WorkerInfo`] markers: at least one marker, and
    /// every marker lists it. A worker predating the markers writes none and
    /// would silently drop a [`RunSpec`] field it doesn't know, so no marker
    /// ⇒ refuse.
    ///
    /// Residual gap, inherent to a handshake-free dead drop: an old worker
    /// polling the SAME bucket alongside an upgraded one is invisible here
    /// and can still claim the job.
    async fn require_worker_capability(
        &self,
        capability: &str,
        what: &str,
    ) -> Result<(), HostConnectorError> {
        let bodies = self
            .bucket
            .list_worker_info()
            .await
            .map_err(bucket_err_to_unreachable)?;
        let infos: Vec<Option<WorkerInfo>> = bodies
            .iter()
            .map(|b| serde_json::from_slice(b).ok())
            .collect();
        let lacking: Vec<String> = infos
            .iter()
            .filter_map(|i| match i {
                Some(i) if i.capabilities.iter().any(|c| c == capability) => None,
                Some(i) => Some(format!("{} (rupu {})", i.worker_id, i.rupu_version)),
                None => Some("an unreadable worker marker".to_string()),
            })
            .collect();
        if infos.is_empty() {
            return Err(HostConnectorError::Unsupported(format!(
                "{what}: no pull worker on bucket host {} has advertised support \
                 (none has written a nodes/<worker>.json marker); upgrade rupu on its \
                 workers (`rupu node pull`)",
                self.host_id
            )));
        }
        if !lacking.is_empty() {
            return Err(HostConnectorError::Unsupported(format!(
                "{what}: pull worker(s) on bucket host {} do not support it: {}; \
                 upgrade rupu on them",
                self.host_id,
                lacking.join(", ")
            )));
        }
        Ok(())
    }
}

impl BucketHostConnector {
    /// The capabilities EVERY pull worker on this bucket advertised (any of
    /// them may claim a job), and their versions for a log line. No marker,
    /// or an unreadable one, contributes nothing: an empty set.
    async fn common_worker_capabilities(
        &self,
    ) -> Result<(Vec<String>, String), HostConnectorError> {
        let bodies = self
            .bucket
            .list_worker_info()
            .await
            .map_err(bucket_err_to_unreachable)?;
        let infos: Vec<Option<WorkerInfo>> = bodies
            .iter()
            .map(|b| serde_json::from_slice(b).ok())
            .collect();
        let versions = infos
            .iter()
            .map(|i| match i {
                Some(i) => format!("{} (rupu {})", i.worker_id, i.rupu_version),
                None => "an unreadable worker marker".to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut common: Option<Vec<String>> = None;
        for info in &infos {
            let caps = info
                .as_ref()
                .map(|i| i.capabilities.clone())
                .unwrap_or_default();
            common = Some(match common {
                None => caps,
                Some(prev) => prev.into_iter().filter(|c| caps.contains(c)).collect(),
            });
        }
        let versions = if versions.is_empty() {
            "no worker marker".to_string()
        } else {
            versions
        };
        Ok((common.unwrap_or_default(), versions))
    }
}

fn bucket_err_to_unreachable(e: BucketError) -> HostConnectorError {
    HostConnectorError::Unreachable(e.to_string())
}

// ── HostConnector impl ────────────────────────────────────────────────────────

#[async_trait::async_trait]
impl HostConnector for BucketHostConnector {
    fn managed_execution_is_external(&self) -> bool {
        true
    }

    async fn info(&self) -> Result<HostInfo, HostConnectorError> {
        let reachable = self.bucket.probe().await.is_ok();
        Ok(HostInfo {
            reachable,
            version: None,
            capabilities: HostCapabilities::default(),
        })
    }

    async fn launch_run(&self, req: LaunchRequest) -> Result<String, HostConnectorError> {
        let run_id = format!("run_{}", Ulid::new());

        let spec = RunSpec {
            skill_bundle: None,
            messaging: Default::default(),
            kind: RunSpecKind::Workflow,
            name: req.workflow.clone(),
            inputs: req.inputs.clone(),
            prompt: None,
            mode: req.mode.clone(),
            target: req.target.clone(),
            findings_profile: None,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            codename: None,
        };

        self.mirror
            .create_run(&run_id, &self.host_id, &spec)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))?;

        let bytes = match serde_json::to_vec(&spec) {
            Ok(bytes) => bytes,
            Err(e) => {
                let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
                return Err(HostConnectorError::Invalid(e.to_string()));
            }
        };
        if let Err(e) = self.bucket.put_job(&run_id, &bytes).await {
            let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
            return Err(bucket_err_to_unreachable(e));
        }

        Ok(run_id)
    }

    async fn launch_agent(&self, req: AgentLaunchRequest) -> Result<String, HostConnectorError> {
        // Before the mirror run exists, so a refusal leaves nothing behind.
        // An older worker would drop `RunSpec.skill_bundle` and run the unit
        // without the skills shipped to it.
        if req.skill_bundle.is_some() {
            self.require_worker_capability(
                CAP_AGENT_SKILL_BUNDLE,
                "this run's shipped skills cannot be delivered",
            )
            .await?;
        }
        if let Some(profile) = req.findings_profile {
            self.require_worker_capability(
                CAP_AGENT_FINDINGS_PROFILE,
                &format!("this run cannot be held to the `{profile}` findings profile"),
            )
            .await?;
        }
        if !req.engagement_profiles.is_empty() {
            self.require_worker_capability(
                CAP_AGENT_ENGAGEMENT_PROFILE,
                &format!(
                    "this run cannot run under the `{}` engagement profile(s)",
                    req.engagement_profiles.join(",")
                ),
            )
            .await?;
        }
        if !req.skills.is_empty() || !req.preload_skills.is_empty() {
            self.require_worker_capability(
                CAP_AGENT_SKILLS,
                "this run's workflow-step skills cannot be delivered",
            )
            .await?;
        }
        if let Some((feature, what)) = messaging_capability(&req.messaging) {
            self.require_worker_capability(feature, what).await?;
        }

        // A coordinator-minted id (a placed unit's) keys the job, and every
        // worker runs under its job's key (`rupu run --run-id`).
        let run_id = req.run_id_or_mint().map_err(HostConnectorError::Invalid)?;
        let run = req
            .agent_run(&run_id)
            .map_err(HostConnectorError::Invalid)?;
        let codename = match &run.codename {
            Some(_) => {
                let (caps, versions) = self.common_worker_capabilities().await?;
                spec_peer_codename(&run, &caps, &self.host_id, Some(&versions))
            }
            None => None,
        };

        let spec = RunSpec {
            skill_bundle: req.skill_bundle.clone(),
            messaging: req.messaging.clone(),
            kind: RunSpecKind::Agent,
            name: req.agent.clone(),
            inputs: std::collections::BTreeMap::new(),
            prompt: req.prompt.clone(),
            mode: req.mode.clone(),
            target: req.target.clone(),
            findings_profile: req.findings_profile,
            engagement_profiles: req.engagement_profiles.clone(),
            skills: req.skills.clone(),
            preload_skills: req.preload_skills.clone(),
            codename,
        };

        self.mirror
            .create_run(&run_id, &self.host_id, &spec)
            .await
            .map_err(|e| HostConnectorError::Invalid(e.to_string()))?;

        let bytes = match serde_json::to_vec(&spec) {
            Ok(bytes) => bytes,
            Err(e) => {
                let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
                return Err(HostConnectorError::Invalid(e.to_string()));
            }
        };
        if let Err(e) = self.bucket.put_job(&run_id, &bytes).await {
            let _ = self.mirror.finish(&run_id, &self.host_id, "failed").await;
            return Err(bucket_err_to_unreachable(e));
        }

        Ok(run_id)
    }

    async fn ship_skills(&self, bundle: &SkillBundle) -> Result<ShipOutcome, HostConnectorError> {
        if bundle.is_empty() {
            return Ok(ShipOutcome::NotNeeded);
        }
        // Checked before `ship_through`, so the downgrade is never memoised:
        // a worker that upgrades later is picked up by the next unit.
        match self
            .require_worker_capability(CAP_AGENT_SKILL_BUNDLE, "shipped skills")
            .await
        {
            Err(HostConnectorError::Unsupported(m)) => return Ok(ShipOutcome::Unsupported(m)),
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        let who = self.host_id.clone();
        skill_ship::ship_through(&self.ship_memo, bundle, &who, |pending| async move {
            for p in &pending {
                self.bucket
                    .put_skill(&p.hash.hex(), &p.bytes)
                    .await
                    .map_err(|e| {
                        HostConnectorError::Unreachable(format!(
                            "host {}: shipping skill {}: {e}",
                            self.host_id, p.name
                        ))
                    })?;
            }
            Ok(Transfer::Done)
        })
        .await
    }

    async fn start_session(&self, _req: SessionStartRequest) -> Result<String, HostConnectorError> {
        Err(HostConnectorError::Invalid(
            "sessions not supported over bucket (slice 2b)".into(),
        ))
    }

    async fn send_session_turn(
        &self,
        _req: SendMessageRequest,
    ) -> Result<String, HostConnectorError> {
        Err(HostConnectorError::Invalid(
            "sessions not supported over bucket (slice 2b)".into(),
        ))
    }

    async fn list_runs(
        &self,
        params: RunListQuery,
    ) -> Result<Vec<serde_json::Value>, HostConnectorError> {
        let (store, id, pricing) = (
            Arc::clone(&self.run_store),
            self.host_id.clone(),
            Arc::clone(&self.pricing),
        );
        blocking_host(move || mirror_list_runs(&store, &id, &params, &pricing)).await
    }

    async fn get_run(&self, run_id: &str) -> Result<serde_json::Value, HostConnectorError> {
        let (store, id, pricing) = (
            Arc::clone(&self.run_store),
            self.host_id.clone(),
            Arc::clone(&self.pricing),
        );
        let run_id = run_id.to_string();
        blocking_host(move || mirror_get_run(&store, &id, &run_id, &pricing)).await
    }

    async fn approve_run(&self, run_id: &str, mode: &str) -> Result<(), HostConnectorError> {
        let mode_val = if mode.is_empty() {
            None
        } else {
            Some(mode.to_string())
        };
        self.put_control_envelope(
            run_id,
            ControlEnvelope {
                kind: "approve".to_string(),
                mode: mode_val,
                reason: None,
            },
        )
        .await
    }

    async fn reject_run(
        &self,
        run_id: &str,
        reason: Option<&str>,
    ) -> Result<(), HostConnectorError> {
        self.put_control_envelope(
            run_id,
            ControlEnvelope {
                kind: "reject".to_string(),
                mode: None,
                reason: reason.map(|r| r.to_string()),
            },
        )
        .await
    }

    async fn cancel_run(&self, run_id: &str) -> Result<(), HostConnectorError> {
        self.put_control_envelope(
            run_id,
            ControlEnvelope {
                kind: "cancel".to_string(),
                mode: None,
                reason: None,
            },
        )
        .await
    }

    /// The mirrored stream. Complete once the run is terminal: the worker
    /// writes its finished marker only after every coverage upload landed,
    /// and the poll that finishes the run here lists after reading the
    /// marker.
    async fn land_run_netflow(
        &self,
        _run_id: &str,
        _terminal: bool,
        _runs_root: &std::path::Path,
    ) -> Result<crate::host::connector::NetflowLanding, HostConnectorError> {
        Ok(crate::host::connector::NetflowLanding::ByMirror)
    }
    async fn unit_coverage(
        &self,
        run_id: &str,
    ) -> Result<crate::host::connector::CoverageRead, HostConnectorError> {
        let bytes = crate::host::connector::mirror_unit_coverage(&self.run_store, run_id).await?;
        Ok(crate::host::connector::CoverageRead {
            bytes,
            complete: true,
        })
    }
    /// A bucket carries no messages.
    async fn list_messages(
        &self,
        _id: &str,
        _q: ViewQuery,
    ) -> Result<MessagesView, HostConnectorError> {
        Err(crate::host::messages::no_message_transport("bucket"))
    }

    async fn send_operator_message(
        &self,
        _id: &str,
        _msg: OperatorMessageRequest,
    ) -> Result<OperatorSendReply, HostConnectorError> {
        Err(crate::host::messages::no_message_transport("bucket"))
    }

    /// A bucket carries no boards.
    async fn run_board(
        &self,
        _id: &str,
    ) -> Result<rupu_runtime::services::board::BoardView, HostConnectorError> {
        Err(crate::host::messages::no_board_transport("bucket"))
    }

    async fn pull_finding_artifact(
        &self,
        sha256: &str,
        dest: &std::path::Path,
        max_bytes: u64,
    ) -> Result<(), HostConnectorError> {
        crate::host::connector::validate_sha256(sha256)?;
        self.bucket
            .get_artifact_to_file(sha256, dest, max_bytes)
            .await
            .map_err(|e| match e {
                BucketError::NotFound(_) => HostConnectorError::NotFound(format!(
                    "artifact {sha256} was not uploaded to bucket host {} (the run may not \
                     have finished yet — a worker uploads its blobs when the run ends — its \
                     worker may predate artifact upload, or the upload failed)",
                    self.host_id
                )),
                other => bucket_err_to_unreachable(other),
            })
    }

    async fn stream_run_events(&self, run_id: &str) -> Result<EventByteStream, HostConnectorError> {
        self.stream_run_events_after(run_id, 0).await
    }

    async fn stream_run_events_after(
        &self,
        run_id: &str,
        after: u64,
    ) -> Result<EventByteStream, HostConnectorError> {
        mirror_stream_run_events(&self.run_store, &self.host_id, run_id, after).await
    }

    async fn get_transcript(&self, path: &str) -> Result<serde_json::Value, HostConnectorError> {
        read_transcript_file(path).await
    }

    /// SSH/Tunnel/Bucket runs are created in, and tailed into, the
    /// coordinator's own `RunStore` by `NodeMirror`, so run-scoped detail
    /// endpoints read that mirror instead of the wire.
    fn serves_runs_from_local_mirror(&self) -> bool {
        true
    }

    /// `launch_agent` sends a supplied id as the job's run id, which every
    /// node has run under (`rupu run --run-id`) since the first tunnel slice.
    fn honours_supplied_run_id(&self) -> bool {
        true
    }

    async fn proxy_get_json(
        &self,
        _path_and_query: &str,
    ) -> Result<serde_json::Value, HostConnectorError> {
        Err(HostConnectorError::Invalid(
            "proxy_get_json is not supported for bucket hosts".into(),
        ))
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use object_store::memory::InMemory;

    use super::*;
    use crate::host::bucket::ObjectStoreBucket;
    use rupu_runtime::argv::LaunchMessaging;

    fn make_conn() -> (
        BucketHostConnector,
        Arc<RunStore>,
        Arc<dyn Bucket>,
        tempfile::TempDir,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(tmp.path().join("runs")));
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let bucket: Arc<dyn Bucket> = Arc::new(ObjectStoreBucket::new(
            Arc::new(InMemory::new()),
            "test/host_bucket_1",
        ));
        let conn = BucketHostConnector::new(
            "host_bucket_1",
            Arc::clone(&bucket),
            mirror,
            Arc::clone(&run_store),
            Arc::new(crate::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        (conn, run_store, bucket, tmp)
    }

    #[tokio::test]
    async fn launch_run_mints_id_creates_mirror_and_puts_job() {
        let (conn, run_store, bucket, _tmp) = make_conn();

        let run_id = conn
            .launch_run(LaunchRequest {
                engagement_profiles: Vec::new(),
                file: None,
                workflow: "deploy".into(),
                inputs: Default::default(),
                mode: Some("bypass".into()),
                target: None,
                working_dir: None,
            })
            .await
            .unwrap();

        // run_id starts with run_
        assert!(run_id.starts_with("run_"), "run_id must start with run_");

        // Mirror run was created, attributed to host_bucket_1.
        let rec = run_store.load(&run_id).unwrap();
        assert_eq!(
            rec.worker_id.as_deref(),
            Some("host_bucket_1"),
            "worker_id must equal host_id"
        );

        // A job envelope is in the bucket containing the workflow name.
        let job_bytes = bucket.get_job(&run_id).await.unwrap();
        let spec: serde_json::Value = serde_json::from_slice(&job_bytes).unwrap();
        assert_eq!(
            spec.get("name").and_then(|v| v.as_str()),
            Some("deploy"),
            "job envelope must contain the workflow name"
        );
        assert_eq!(
            spec.get("kind").and_then(|v| v.as_str()),
            Some("workflow"),
            "job envelope kind must be 'workflow'"
        );
    }

    #[tokio::test]
    async fn launch_agent_puts_agent_kind_job() {
        let (conn, _run_store, bucket, _tmp) = make_conn();

        let run_id = conn
            .launch_agent(AgentLaunchRequest {
                model: None,
                provider: None,
                continue_from: None,
                codename: None,
                agent: "my-agent".into(),
                prompt: Some("do something".into()),
                mode: None,
                target: None,
                working_dir: None,
                run_id: None,
                findings_profile: None,
                engagement_profiles: Vec::new(),
                skills: Vec::new(),
                preload_skills: Vec::new(),
                skill_bundle: None,
                messaging: Default::default(),
            })
            .await
            .unwrap();

        let job_bytes = bucket.get_job(&run_id).await.unwrap();
        let spec: serde_json::Value = serde_json::from_slice(&job_bytes).unwrap();
        assert_eq!(
            spec.get("kind").and_then(|v| v.as_str()),
            Some("agent"),
            "job envelope kind must be 'agent'"
        );
        assert_eq!(spec.get("name").and_then(|v| v.as_str()), Some("my-agent"));
    }

    #[tokio::test]
    async fn unit_coverage_reads_the_mirrored_stream() {
        let (conn, run_store, _bucket, _tmp) = make_conn();
        let run_id = conn.launch_agent(profile_req(None)).await.unwrap();
        let p = rupu_coverage::stream_path(&run_store.root, &run_id);
        std::fs::write(&p, b"{\"ledger\":\"begin\",\"v\":1,\"run_id\":\"x\"}\n").unwrap();
        let read = conn.unit_coverage(&run_id).await.unwrap();
        assert!(read.bytes.starts_with(b"{\"ledger\":\"begin\""));
        assert!(read.complete, "the marker follows the uploads: complete");
    }

    fn profile_req(profile: Option<rupu_coverage::FindingProfile>) -> AgentLaunchRequest {
        AgentLaunchRequest {
            model: None,
            provider: None,
            continue_from: None,
            agent: "sec".into(),
            prompt: Some("audit".into()),
            mode: None,
            target: None,
            working_dir: None,
            run_id: None,
            findings_profile: profile,
            engagement_profiles: Vec::new(),
            skills: Vec::new(),
            preload_skills: Vec::new(),
            skill_bundle: None,
            messaging: Default::default(),
            codename: None,
        }
    }

    async fn put_worker(bucket: &Arc<dyn Bucket>, id: &str, caps: &[&str]) {
        let info = WorkerInfo {
            worker_id: id.into(),
            rupu_version: "9.9.9".into(),
            capabilities: caps.iter().map(|c| c.to_string()).collect(),
        };
        bucket
            .put_worker_info(id, &serde_json::to_vec(&info).unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn launch_agent_carries_the_findings_profile_to_a_capable_worker() {
        let (conn, _run_store, bucket, _tmp) = make_conn();
        put_worker(&bucket, "node_a", &[CAP_AGENT_FINDINGS_PROFILE]).await;

        let run_id = conn
            .launch_agent(profile_req(Some(rupu_coverage::FindingProfile::Summary)))
            .await
            .unwrap();

        let spec: RunSpec =
            serde_json::from_slice(&bucket.get_job(&run_id).await.unwrap()).unwrap();
        assert_eq!(
            spec.findings_profile,
            Some(rupu_coverage::FindingProfile::Summary)
        );
    }

    fn engaged_req(ids: &[&str]) -> AgentLaunchRequest {
        let mut req = profile_req(None);
        req.engagement_profiles = ids.iter().map(|s| s.to_string()).collect();
        req
    }

    #[tokio::test]
    async fn launch_agent_carries_the_engagement_to_a_capable_worker() {
        let (conn, _run_store, bucket, _tmp) = make_conn();
        put_worker(&bucket, "node_a", &[CAP_AGENT_ENGAGEMENT_PROFILE]).await;

        let run_id = conn.launch_agent(engaged_req(&["network"])).await.unwrap();

        let spec: RunSpec =
            serde_json::from_slice(&bucket.get_job(&run_id).await.unwrap()).unwrap();
        assert_eq!(spec.engagement_profiles, ["network"]);
    }

    #[tokio::test]
    async fn launch_agent_refuses_an_engagement_when_a_worker_lacks_support() {
        let (conn, run_store, bucket, _tmp) = make_conn();
        put_worker(&bucket, "node_new", &[CAP_AGENT_ENGAGEMENT_PROFILE]).await;
        // Advertises the findings profile, but predates engagements.
        put_worker(&bucket, "node_mid", &[CAP_AGENT_FINDINGS_PROFILE]).await;

        let err = conn
            .launch_agent(engaged_req(&["network"]))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m)
                if m.contains("node_mid") && m.contains("`network`")),
            "{err:?}"
        );
        // Refused before anything was written: no job, no orphaned mirror run.
        assert!(bucket.list_jobs().await.unwrap().is_empty());
        assert!(run_store.list().unwrap().is_empty());
    }

    /// A placed unit's workflow `messaging:` switch, the capability it
    /// needs and the refusal without it.
    fn messaging_cases() -> [(LaunchMessaging, &'static str, &'static str); 2] {
        use crate::node::protocol::{CAP_AGENT_MESSAGING_TOOLS, CAP_AGENT_NO_MESSAGING};
        [
            (
                LaunchMessaging::Off,
                CAP_AGENT_NO_MESSAGING,
                "cannot run with its messaging off",
            ),
            (
                LaunchMessaging::Tools(vec!["msg.send".into()]),
                CAP_AGENT_MESSAGING_TOOLS,
                "cannot run with only its workflow's messaging tools",
            ),
        ]
    }

    fn messaging_req(messaging: LaunchMessaging) -> AgentLaunchRequest {
        let mut req = profile_req(None);
        req.messaging = messaging;
        req
    }

    #[tokio::test]
    async fn launch_agent_carries_messaging_to_a_capable_worker() {
        for (messaging, cap, _) in messaging_cases() {
            let (conn, _run_store, bucket, _tmp) = make_conn();
            put_worker(&bucket, "node_a", &[cap]).await;

            let run_id = conn
                .launch_agent(messaging_req(messaging.clone()))
                .await
                .unwrap();

            let spec: RunSpec =
                serde_json::from_slice(&bucket.get_job(&run_id).await.unwrap()).unwrap();
            assert_eq!(spec.messaging, messaging);
            let rupu_runtime::argv::RunArgv::Agent(run) = spec.run_argv(&run_id).unwrap() else {
                panic!("an agent job is a `rupu run`");
            };
            assert_eq!(run.messaging, messaging);
        }
    }

    /// Each worker must advertise what the launch's messaging needs: one
    /// advertising `agent.no_messaging` only is refused a tools launch.
    #[tokio::test]
    async fn launch_agent_refuses_messaging_when_a_worker_lacks_support() {
        for (messaging, cap, refusal) in messaging_cases() {
            let (conn, run_store, bucket, _tmp) = make_conn();
            put_worker(&bucket, "node_new", &[cap]).await;
            let other = if cap == crate::node::protocol::CAP_AGENT_NO_MESSAGING {
                crate::node::protocol::CAP_AGENT_MESSAGING_TOOLS
            } else {
                crate::node::protocol::CAP_AGENT_NO_MESSAGING
            };
            // Advertises the other launch features, but not this one.
            put_worker(
                &bucket,
                "node_mid",
                &[CAP_AGENT_FINDINGS_PROFILE, CAP_AGENT_SKILLS, other],
            )
            .await;

            let err = conn
                .launch_agent(messaging_req(messaging.clone()))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, HostConnectorError::Unsupported(m)
                    if m.contains("node_mid")
                        && m.contains(refusal)
                        && m.contains("upgrade rupu")),
                "{messaging:?}: {err:?}"
            );
            assert!(bucket.list_jobs().await.unwrap().is_empty());
            assert!(run_store.list().unwrap().is_empty());
        }
    }

    fn skilled_req() -> AgentLaunchRequest {
        let mut req = profile_req(None);
        req.skills = vec!["pdf".into()];
        req.preload_skills = vec!["house-style".into()];
        req
    }

    #[tokio::test]
    async fn launch_agent_carries_the_skills_to_a_capable_worker() {
        let (conn, _run_store, bucket, _tmp) = make_conn();
        put_worker(&bucket, "node_a", &[CAP_AGENT_SKILLS]).await;

        let run_id = conn.launch_agent(skilled_req()).await.unwrap();

        let spec: RunSpec =
            serde_json::from_slice(&bucket.get_job(&run_id).await.unwrap()).unwrap();
        assert_eq!(spec.skills, ["pdf"]);
        assert_eq!(spec.preload_skills, ["house-style"]);
    }

    #[tokio::test]
    async fn launch_agent_refuses_skills_when_a_worker_lacks_support() {
        let (conn, run_store, bucket, _tmp) = make_conn();
        put_worker(&bucket, "node_new", &[CAP_AGENT_SKILLS]).await;
        // Advertises the other launch features, but predates skills.
        put_worker(
            &bucket,
            "node_mid",
            &[CAP_AGENT_FINDINGS_PROFILE, CAP_AGENT_ENGAGEMENT_PROFILE],
        )
        .await;

        let err = conn.launch_agent(skilled_req()).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m)
                if m.contains("node_mid") && m.contains("skills") && m.contains("upgrade rupu")),
            "{err:?}"
        );
        // Refused before anything was written: no job, no orphaned mirror run.
        assert!(bucket.list_jobs().await.unwrap().is_empty());
        assert!(run_store.list().unwrap().is_empty());
    }

    fn one_skill_bundle(tmp: &std::path::Path) -> SkillBundle {
        let skill = tmp.join("pdf");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: pdf\ndescription: PDFs.\n---\n\nBody.\n",
        )
        .unwrap();
        SkillBundle::new(vec![Arc::new(
            rupu_skills::load_skill(&skill, rupu_skills::Layer::Global).unwrap(),
        )])
    }

    /// Workers that advertise `agent.skill_bundle`: each skill lands at
    /// `skills/<hash>.tar`, a second ship puts nothing, and the manifest the
    /// launch carries reaches the job's `RunSpec`.
    #[tokio::test]
    async fn skills_are_shipped_once_and_the_bundle_rides_the_job() {
        let (conn, _run_store, bucket, tmp) = make_conn();
        put_worker(&bucket, "w1", &[CAP_AGENT_SKILL_BUNDLE]).await;
        let bundle = one_skill_bundle(tmp.path());
        let packed = bundle.pack().unwrap();
        let hash = packed[0].hash.hex();

        let manifest = match conn.ship_skills(&bundle).await.unwrap() {
            ShipOutcome::Shipped(m) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            bucket.get_skill(&hash, u64::MAX).await.unwrap(),
            packed[0].bytes
        );

        assert_eq!(super::super::key_skill(&hash), format!("skills/{hash}.tar"));
        assert!(matches!(
            conn.ship_skills(&bundle).await.unwrap(),
            ShipOutcome::Shipped(m) if m == manifest
        ));

        let mut req = profile_req(None);
        req.skill_bundle = Some(manifest.clone());
        let run_id = conn.launch_agent(req).await.unwrap();
        let job: RunSpec = serde_json::from_slice(&bucket.get_job(&run_id).await.unwrap()).unwrap();
        assert_eq!(job.skill_bundle, Some(manifest));
    }

    /// A second ship puts nothing: a bucket that counts `put_skill` calls.
    #[tokio::test]
    async fn a_second_ship_puts_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Counting {
            inner: ObjectStoreBucket,
            puts: AtomicUsize,
        }
        // Only the methods the connector touches on this path are forwarded.
        #[async_trait::async_trait]
        impl Bucket for Counting {
            async fn put_job(&self, r: &str, b: &[u8]) -> Result<(), BucketError> {
                self.inner.put_job(r, b).await
            }
            async fn list_jobs(&self) -> Result<Vec<String>, BucketError> {
                self.inner.list_jobs().await
            }
            async fn claim_job(&self, r: &str, w: &str) -> Result<bool, BucketError> {
                self.inner.claim_job(r, w).await
            }
            async fn get_job(&self, r: &str) -> Result<Vec<u8>, BucketError> {
                self.inner.get_job(r).await
            }
            async fn put_control(&self, r: &str, s: u64, b: &[u8]) -> Result<(), BucketError> {
                self.inner.put_control(r, s, b).await
            }
            async fn list_control(&self, r: &str) -> Result<Vec<(u64, Vec<u8>)>, BucketError> {
                self.inner.list_control(r).await
            }
            async fn put_result(&self, r: &str, k: &str, b: &[u8]) -> Result<(), BucketError> {
                self.inner.put_result(r, k, b).await
            }
            async fn list_results(&self, r: &str) -> Result<Vec<(String, Vec<u8>)>, BucketError> {
                self.inner.list_results(r).await
            }
            async fn put_finished(&self, r: &str, s: &str) -> Result<(), BucketError> {
                self.inner.put_finished(r, s).await
            }
            async fn get_finished(&self, r: &str) -> Result<Option<String>, BucketError> {
                self.inner.get_finished(r).await
            }
            async fn probe(&self) -> Result<(), BucketError> {
                self.inner.probe().await
            }
            async fn put_worker_info(&self, i: &str, b: &[u8]) -> Result<(), BucketError> {
                self.inner.put_worker_info(i, b).await
            }
            async fn list_worker_info(&self) -> Result<Vec<Vec<u8>>, BucketError> {
                self.inner.list_worker_info().await
            }
            async fn artifact_exists(&self, s: &str) -> Result<bool, BucketError> {
                self.inner.artifact_exists(s).await
            }
            async fn put_artifact_file(
                &self,
                s: &str,
                p: &std::path::Path,
            ) -> Result<(), BucketError> {
                self.inner.put_artifact_file(s, p).await
            }
            async fn get_artifact_to_file(
                &self,
                s: &str,
                d: &std::path::Path,
                m: u64,
            ) -> Result<(), BucketError> {
                self.inner.get_artifact_to_file(s, d, m).await
            }
            async fn put_skill(&self, h: &str, b: &[u8]) -> Result<(), BucketError> {
                self.puts.fetch_add(1, Ordering::SeqCst);
                self.inner.put_skill(h, b).await
            }
            async fn get_skill(&self, h: &str, m: u64) -> Result<Vec<u8>, BucketError> {
                self.inner.get_skill(h, m).await
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(tmp.path().join("runs")));
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let counting = Arc::new(Counting {
            inner: ObjectStoreBucket::new(Arc::new(InMemory::new()), "t/h"),
            puts: AtomicUsize::new(0),
        });
        let bucket: Arc<dyn Bucket> = counting.clone();
        let conn = BucketHostConnector::new(
            "h",
            Arc::clone(&bucket),
            mirror,
            run_store,
            Arc::new(crate::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        put_worker(&bucket, "w1", &[CAP_AGENT_SKILL_BUNDLE]).await;
        let bundle = one_skill_bundle(tmp.path());
        conn.ship_skills(&bundle).await.unwrap();
        assert_eq!(counting.puts.load(Ordering::SeqCst), 1);
        conn.ship_skills(&bundle).await.unwrap();
        assert_eq!(counting.puts.load(Ordering::SeqCst), 1, "memoised");
    }

    /// A bucket whose worker listing fails: the capability was never
    /// confirmed, so the ship is an error and nothing is put.
    #[tokio::test]
    async fn a_failed_capability_check_is_an_error_and_puts_nothing() {
        struct NoList(ObjectStoreBucket);
        #[async_trait::async_trait]
        impl Bucket for NoList {
            async fn put_job(&self, r: &str, b: &[u8]) -> Result<(), BucketError> {
                self.0.put_job(r, b).await
            }
            async fn list_jobs(&self) -> Result<Vec<String>, BucketError> {
                self.0.list_jobs().await
            }
            async fn claim_job(&self, r: &str, w: &str) -> Result<bool, BucketError> {
                self.0.claim_job(r, w).await
            }
            async fn get_job(&self, r: &str) -> Result<Vec<u8>, BucketError> {
                self.0.get_job(r).await
            }
            async fn put_control(&self, r: &str, s: u64, b: &[u8]) -> Result<(), BucketError> {
                self.0.put_control(r, s, b).await
            }
            async fn list_control(&self, r: &str) -> Result<Vec<(u64, Vec<u8>)>, BucketError> {
                self.0.list_control(r).await
            }
            async fn put_result(&self, r: &str, k: &str, b: &[u8]) -> Result<(), BucketError> {
                self.0.put_result(r, k, b).await
            }
            async fn list_results(&self, r: &str) -> Result<Vec<(String, Vec<u8>)>, BucketError> {
                self.0.list_results(r).await
            }
            async fn put_finished(&self, r: &str, s: &str) -> Result<(), BucketError> {
                self.0.put_finished(r, s).await
            }
            async fn get_finished(&self, r: &str) -> Result<Option<String>, BucketError> {
                self.0.get_finished(r).await
            }
            async fn probe(&self) -> Result<(), BucketError> {
                self.0.probe().await
            }
            async fn put_worker_info(&self, i: &str, b: &[u8]) -> Result<(), BucketError> {
                self.0.put_worker_info(i, b).await
            }
            async fn list_worker_info(&self) -> Result<Vec<Vec<u8>>, BucketError> {
                Err(BucketError::Io("listing down".into()))
            }
            async fn artifact_exists(&self, s: &str) -> Result<bool, BucketError> {
                self.0.artifact_exists(s).await
            }
            async fn put_artifact_file(
                &self,
                s: &str,
                p: &std::path::Path,
            ) -> Result<(), BucketError> {
                self.0.put_artifact_file(s, p).await
            }
            async fn get_artifact_to_file(
                &self,
                s: &str,
                d: &std::path::Path,
                m: u64,
            ) -> Result<(), BucketError> {
                self.0.get_artifact_to_file(s, d, m).await
            }
            async fn put_skill(&self, h: &str, b: &[u8]) -> Result<(), BucketError> {
                self.0.put_skill(h, b).await
            }
            async fn get_skill(&self, h: &str, m: u64) -> Result<Vec<u8>, BucketError> {
                self.0.get_skill(h, m).await
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(tmp.path().join("runs")));
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let bucket: Arc<dyn Bucket> = Arc::new(NoList(ObjectStoreBucket::new(
            Arc::new(InMemory::new()),
            "t/h",
        )));
        let conn = BucketHostConnector::new(
            "h",
            Arc::clone(&bucket),
            mirror,
            run_store,
            Arc::new(crate::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        let bundle = one_skill_bundle(tmp.path());
        let hash = bundle.pack().unwrap()[0].hash.hex();
        assert!(matches!(
            conn.ship_skills(&bundle).await,
            Err(HostConnectorError::Unreachable(_))
        ));
        assert!(matches!(
            bucket.get_skill(&hash, u64::MAX).await,
            Err(BucketError::NotFound(_))
        ));
    }

    /// A pool with a worker lacking the capability: a visible downgrade,
    /// nothing put, nothing memoised (a later upgrade is honoured), and a
    /// launch carrying a bundle is refused before any job or mirror run.
    #[tokio::test]
    async fn an_incapable_pool_downgrades_and_refuses_a_bundle_launch() {
        let (conn, run_store, bucket, tmp) = make_conn();
        put_worker(&bucket, "old", &[]).await;
        let bundle = one_skill_bundle(tmp.path());
        let hash = bundle.pack().unwrap()[0].hash.hex();
        assert!(matches!(
            conn.ship_skills(&bundle).await.unwrap(),
            ShipOutcome::Unsupported(m) if m.contains("host_bucket_1") && m.contains("old")
        ));
        assert!(matches!(
            bucket.get_skill(&hash, u64::MAX).await,
            Err(BucketError::NotFound(_))
        ));

        let mut req = profile_req(None);
        req.skill_bundle = Some(rupu_skills::ship::SkillBundleManifest {
            version: 1,
            skills: Vec::new(),
        });
        let err = conn.launch_agent(req).await.unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m) if m.contains("skills")),
            "{err:?}"
        );
        assert!(bucket.list_jobs().await.unwrap().is_empty());
        assert!(run_store.list().unwrap().is_empty());

        // The pool upgrades: the next ship goes through.
        put_worker(&bucket, "old", &[CAP_AGENT_SKILL_BUNDLE]).await;
        assert!(matches!(
            conn.ship_skills(&bundle).await.unwrap(),
            ShipOutcome::Shipped(_)
        ));
    }

    #[tokio::test]
    async fn launch_agent_refuses_a_profile_when_no_worker_advertised_support() {
        let (conn, run_store, bucket, _tmp) = make_conn();

        let err = conn
            .launch_agent(profile_req(Some(rupu_coverage::FindingProfile::Full)))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m) if m.contains("`full`")),
            "{err:?}"
        );
        // Refused before anything was written: no job, no orphaned mirror run.
        assert!(bucket.list_jobs().await.unwrap().is_empty());
        assert!(run_store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn launch_agent_refuses_a_profile_when_any_worker_lacks_support() {
        let (conn, run_store, bucket, _tmp) = make_conn();
        put_worker(&bucket, "node_new", &[CAP_AGENT_FINDINGS_PROFILE]).await;
        put_worker(&bucket, "node_other", &[]).await;

        let err = conn
            .launch_agent(profile_req(Some(rupu_coverage::FindingProfile::Summary)))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, HostConnectorError::Unsupported(m) if m.contains("node_other")),
            "{err:?}"
        );
        assert!(bucket.list_jobs().await.unwrap().is_empty());
        assert!(run_store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn launch_agent_without_a_profile_needs_no_worker_marker() {
        let (conn, _run_store, bucket, _tmp) = make_conn();
        let run_id = conn.launch_agent(profile_req(None)).await.unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&bucket.get_job(&run_id).await.unwrap()).unwrap();
        assert!(
            raw.get("findings_profile").is_none(),
            "no override ⇒ the envelope is byte-compatible with older workers: {raw}"
        );
    }

    #[tokio::test]
    async fn cancel_approve_reject_write_control_envelopes() {
        let (conn, _run_store, bucket, _tmp) = make_conn();

        // Dispatch a run first so the run_id is valid for mirror.
        let run_id = conn
            .launch_run(LaunchRequest {
                engagement_profiles: Vec::new(),
                file: None,
                workflow: "wf".into(),
                inputs: Default::default(),
                mode: None,
                target: None,
                working_dir: None,
            })
            .await
            .unwrap();

        conn.cancel_run(&run_id).await.unwrap();
        conn.approve_run(&run_id, "bypass").await.unwrap();
        conn.reject_run(&run_id, Some("nope")).await.unwrap();

        let controls = bucket.list_control(&run_id).await.unwrap();
        assert_eq!(controls.len(), 3, "expected 3 control envelopes");

        // seq 0 — cancel
        let env0: ControlEnvelope =
            serde_json::from_slice(&controls[0].1).expect("seq 0 must be valid JSON");
        assert_eq!(env0.kind, "cancel");
        assert!(env0.mode.is_none());
        assert!(env0.reason.is_none());

        // seq 1 — approve with mode=bypass
        let env1: ControlEnvelope =
            serde_json::from_slice(&controls[1].1).expect("seq 1 must be valid JSON");
        assert_eq!(env1.kind, "approve");
        assert_eq!(env1.mode.as_deref(), Some("bypass"));
        assert!(env1.reason.is_none());

        // seq 2 — reject with reason
        let env2: ControlEnvelope =
            serde_json::from_slice(&controls[2].1).expect("seq 2 must be valid JSON");
        assert_eq!(env2.kind, "reject");
        assert!(env2.mode.is_none());
        assert_eq!(env2.reason.as_deref(), Some("nope"));
    }

    #[tokio::test]
    async fn bucket_pause_unsupported() {
        // Bucket has no wiring to reach a node agent's cooperative-pause
        // check (unlike cancel/approve/reject, which just queue a control
        // envelope the node polls for) — it inherits `HostConnector`'s
        // default `Unsupported` for both `pause_run` and `resume_run`
        // rather than faking a pause that never actually lands.
        let (conn, _run_store, bucket, _tmp) = make_conn();
        let run_id = conn
            .launch_run(LaunchRequest {
                engagement_profiles: Vec::new(),
                file: None,
                workflow: "wf".into(),
                inputs: Default::default(),
                mode: None,
                target: None,
                working_dir: None,
            })
            .await
            .unwrap();

        assert!(matches!(
            conn.pause_run(&run_id).await,
            Err(HostConnectorError::Unsupported(_))
        ));
        assert!(matches!(
            conn.resume_run(&run_id).await,
            Err(HostConnectorError::Unsupported(_))
        ));
        // No control envelope was written for either call.
        let controls = bucket.list_control(&run_id).await.unwrap();
        assert!(
            controls.is_empty(),
            "unsupported pause/resume must not queue any control envelope"
        );
    }

    #[tokio::test]
    async fn approve_with_empty_mode_omits_mode_field() {
        let (conn, _run_store, bucket, _tmp) = make_conn();
        let run_id = conn
            .launch_run(LaunchRequest {
                engagement_profiles: Vec::new(),
                file: None,
                workflow: "wf".into(),
                inputs: Default::default(),
                mode: None,
                target: None,
                working_dir: None,
            })
            .await
            .unwrap();

        conn.approve_run(&run_id, "").await.unwrap();

        let controls = bucket.list_control(&run_id).await.unwrap();
        assert_eq!(controls.len(), 1);
        let env: ControlEnvelope = serde_json::from_slice(&controls[0].1).unwrap();
        assert_eq!(env.kind, "approve");
        assert!(
            env.mode.is_none(),
            "empty mode string must be stored as None"
        );
    }

    #[tokio::test]
    async fn info_reachable_true_for_in_memory_bucket() {
        let (conn, _run_store, _bucket, _tmp) = make_conn();
        let info = conn.info().await.unwrap();
        assert!(info.reachable, "in-memory bucket must be reachable");
    }

    #[tokio::test]
    async fn sessions_return_invalid_error() {
        let (conn, _run_store, _bucket, _tmp) = make_conn();
        let err = conn
            .start_session(SessionStartRequest {
                project_notes: None,
                tool_ceiling: None,
                mcp_tools: None,
                mcp_catalog_revision: None,
                effort: None,
                skill_preset: None,
                tools: None,
                agent: "a".into(),
                provider: None,
                model: None,
                workspace_id: None,
                idle: false,
                prompt: None,
                mode: None,
                target: None,
                working_dir: None,
                skills: Vec::new(),
                preload_skills: Vec::new(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Invalid(_)),
            "start_session must return Invalid"
        );
    }

    #[tokio::test]
    async fn proxy_get_json_returns_invalid() {
        let (conn, _run_store, _bucket, _tmp) = make_conn();
        let err = conn.proxy_get_json("/api/anything").await.unwrap_err();
        assert!(
            matches!(err, HostConnectorError::Invalid(_)),
            "proxy_get_json must return Invalid"
        );
    }

    // ── pull_finding_artifact ─────────────────────────────────────────────────

    #[tokio::test]
    async fn pull_finding_artifact_streams_a_workers_uploaded_blob() {
        let (conn, _run_store, bucket, tmp) = make_conn();
        let sha = "ab".repeat(32);
        let src = tmp.path().join("blob");
        std::fs::write(&src, b"poc bytes").unwrap();
        bucket.put_artifact_file(&sha, &src).await.unwrap();

        let dest = tmp.path().join("pulled");
        conn.pull_finding_artifact(&sha, &dest, 9).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"poc bytes");

        // More than the recorded size arriving is refused (the caller removes
        // `dest`).
        let err = conn
            .pull_finding_artifact(&sha, &tmp.path().join("capped"), 8)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("exceeds its recorded 8 bytes"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn pull_finding_artifact_not_uploaded_is_not_found_naming_the_host() {
        let (conn, _run_store, _bucket, tmp) = make_conn();
        let sha = "cd".repeat(32);
        let err = conn
            .pull_finding_artifact(&sha, &tmp.path().join("out"), 9)
            .await
            .unwrap_err();
        match err {
            HostConnectorError::NotFound(msg) => {
                assert!(msg.contains(&sha), "{msg}");
                assert!(msg.contains("host_bucket_1"), "{msg}");
                assert!(msg.contains("not uploaded"), "{msg}");
                // Blobs upload when the run ends, so "not there yet" is a cause.
                assert!(msg.contains("may not have finished"), "{msg}");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        assert!(
            !tmp.path().join("out").exists(),
            "a missing blob must not create dest"
        );
    }

    #[tokio::test]
    async fn pull_finding_artifact_refuses_a_malformed_sha_before_the_bucket() {
        // FailingBucket panics (`unimplemented!`) on any call it isn't scripted
        // for: a malformed sha must be refused without reaching the bucket.
        let tmp = tempfile::tempdir().unwrap();
        let run_store = Arc::new(RunStore::new(tmp.path().join("runs")));
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let conn = BucketHostConnector::new(
            "host_failing",
            Arc::new(FailingBucket),
            mirror,
            run_store,
            Arc::new(crate::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );
        for bad in ["../../etc/passwd", "", "AB", &"AB".repeat(32)] {
            let err = conn
                .pull_finding_artifact(bad, &tmp.path().join("out"), 9)
                .await
                .unwrap_err();
            assert!(
                matches!(err, HostConnectorError::Invalid(_)),
                "{bad:?}: {err:?}"
            );
        }
    }

    // ── FailingBucket: test double whose put_job always fails ─────────────────

    struct FailingBucket;

    #[async_trait::async_trait]
    impl Bucket for FailingBucket {
        async fn put_job(&self, _run_id: &str, _envelope: &[u8]) -> Result<(), BucketError> {
            Err(BucketError::Io("boom".into()))
        }
        async fn list_jobs(&self) -> Result<Vec<String>, BucketError> {
            unimplemented!("FailingBucket::list_jobs")
        }
        async fn claim_job(&self, _run_id: &str, _worker: &str) -> Result<bool, BucketError> {
            unimplemented!("FailingBucket::claim_job")
        }
        async fn get_job(&self, _run_id: &str) -> Result<Vec<u8>, BucketError> {
            unimplemented!("FailingBucket::get_job")
        }
        async fn put_control(
            &self,
            _run_id: &str,
            _seq: u64,
            _envelope: &[u8],
        ) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::put_control")
        }
        async fn list_control(&self, _run_id: &str) -> Result<Vec<(u64, Vec<u8>)>, BucketError> {
            unimplemented!("FailingBucket::list_control")
        }
        async fn put_result(
            &self,
            _run_id: &str,
            _key: &str,
            _body: &[u8],
        ) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::put_result")
        }
        async fn list_results(&self, _run_id: &str) -> Result<Vec<(String, Vec<u8>)>, BucketError> {
            unimplemented!("FailingBucket::list_results")
        }
        async fn put_finished(&self, _run_id: &str, _status: &str) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::put_finished")
        }
        async fn get_finished(&self, _run_id: &str) -> Result<Option<String>, BucketError> {
            unimplemented!("FailingBucket::get_finished")
        }
        async fn probe(&self) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::probe")
        }
        async fn put_worker_info(&self, _worker_id: &str, _body: &[u8]) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::put_worker_info")
        }
        async fn list_worker_info(&self) -> Result<Vec<Vec<u8>>, BucketError> {
            unimplemented!("FailingBucket::list_worker_info")
        }
        async fn artifact_exists(&self, _sha256: &str) -> Result<bool, BucketError> {
            unimplemented!("FailingBucket::artifact_exists")
        }
        async fn put_artifact_file(
            &self,
            _sha256: &str,
            _src: &std::path::Path,
        ) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::put_artifact_file")
        }
        async fn get_artifact_to_file(
            &self,
            _sha256: &str,
            _dest: &std::path::Path,
            _max_bytes: u64,
        ) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::get_artifact_to_file")
        }
        async fn put_skill(&self, _hash: &str, _bytes: &[u8]) -> Result<(), BucketError> {
            unimplemented!("FailingBucket::put_skill")
        }
        async fn get_skill(&self, _hash: &str, _max_bytes: u64) -> Result<Vec<u8>, BucketError> {
            unimplemented!("FailingBucket::get_skill")
        }
    }

    #[tokio::test]
    async fn put_job_failure_cleans_up_mirror_run() {
        let tmp = tempfile::tempdir().unwrap();
        let run_store = Arc::new(rupu_orchestrator::runs::RunStore::new(
            tmp.path().join("runs"),
        ));
        let mirror = Arc::new(NodeMirror::new(Arc::clone(&run_store)));
        let bucket: Arc<dyn Bucket> = Arc::new(FailingBucket);
        let conn = BucketHostConnector::new(
            "host_failing",
            bucket,
            mirror,
            Arc::clone(&run_store),
            Arc::new(crate::customers::CustomerPricing::flat(
                rupu_config::PricingConfig::default(),
            )),
        );

        let err = conn
            .launch_run(LaunchRequest {
                engagement_profiles: Vec::new(),
                file: None,
                workflow: "wf".into(),
                inputs: Default::default(),
                mode: None,
                target: None,
                working_dir: None,
            })
            .await
            .unwrap_err();

        assert!(
            matches!(err, HostConnectorError::Unreachable(_)),
            "put_job failure must map to Unreachable, got: {err:?}"
        );

        // The mirror run must NOT be left Running — cleanup must set it to Failed.
        let runs = run_store.list().unwrap();
        assert_eq!(runs.len(), 1, "exactly one run must exist in the store");
        assert_eq!(
            runs[0].status,
            rupu_orchestrator::RunStatus::Failed,
            "mirror run must be transitioned to Failed, not left Running"
        );
    }
}

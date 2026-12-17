//! Bounded read-only evidence for managed drain. This is a storage observation,
//! not a producer fence, a process killer, or proof that arbitrary local/remote
//! work has stopped. In particular, absent ownership never means managed.

use rupu_runtime::managed_work::{OwnerStamp, Snapshot};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs::File,
    io,
    path::Path,
    time::{Duration, Instant},
};

const MAX_ENTRIES: usize = 1_000;
const MAX_FILE_BYTES: u64 = 1_048_576;
const MAX_ELAPSED: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Observation {
    pub scope: &'static str,
    /// Only the named storage scope was enumerated. The caller must separately
    /// establish producer coverage and journal quiescence.
    pub complete: bool,
    pub scanned_entries: usize,
    pub inspected_records: usize,
    pub owned: Vec<ObservedWork>,
    pub blockers: Vec<Blocker>,
    pub external: Vec<ExcludedWork>,
    /// Not silently covered by the registered-workspace inventory.
    pub uncovered_scopes: Vec<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ObservedWork {
    pub collection: &'static str,
    pub target: String,
    pub owner: OwnerStamp,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ExcludedWork {
    pub collection: &'static str,
    pub target: String,
    pub reason: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Blocker {
    pub collection: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub reason: &'static str,
}

/// Transcript identity includes its actual directory, never only a run ID.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct MetadataKey {
    device: u64,
    inode: u64,
    pub run_id: String,
}
impl MetadataKey {
    pub fn stored_bytes(&self) -> usize {
        16 + self.run_id.len()
    }
}
pub(super) fn metadata_key(dir: &File, id: &str) -> Option<MetadataKey> {
    use std::os::unix::fs::MetadataExt;
    if !safe_target(id) || id.contains('/') {
        return None;
    }
    let metadata = dir.metadata().ok()?;
    Some(MetadataKey {
        device: metadata.dev(),
        inode: metadata.ino(),
        run_id: id.into(),
    })
}
pub(super) fn metadata_key_at(root: &Path, id: &str) -> Option<MetadataKey> {
    metadata_key(&open_absolute(root).ok()?, id)
}
fn recorded_metadata_key(record: &Value, id: &str) -> Option<MetadataKey> {
    if let Some(path) = record.get("transcript_path").and_then(Value::as_str) {
        let path = Path::new(path);
        if path.file_name()?.to_str()? != format!("{id}.jsonl") {
            return None;
        }
        return metadata_key_at(path.parent()?, id);
    }
    metadata_key_at(Path::new(record.get("transcript_dir")?.as_str()?), id)
}

struct Scan<'a> {
    snapshot: &'a Snapshot,
    out: Observation,
    started: Instant,
    stopped: bool,
    covered_runs: BTreeSet<MetadataKey>,
    visited_roots: BTreeSet<(u64, u64, &'static str)>,
    deferred_metadata: BTreeSet<MetadataKey>,
    incremental: bool,
    terminal_owners: Vec<OwnerStamp>,
    parked_owners: Vec<OwnerStamp>,
    remote_owners: Vec<OwnerStamp>,
    sidecar_agents: Vec<OwnerStamp>,
}

/// The whole-instance scan in one pass. Production drains through the
/// incremental [`Cache`](super::managed_drain_scan::Cache); this one-shot form
/// is what the tests below pin the scan rules with.
#[cfg(test)]
pub(crate) fn observe(global: &Path, snapshot: &Snapshot) -> Observation {
    let mut scan = Scan {
        snapshot,
        out: Observation {
            scope: "managed_instance_recorded_storage",
            complete: snapshot.complete && !snapshot.truncated,
            scanned_entries: 0,
            inspected_records: 0,
            owned: Vec::new(),
            blockers: Vec::new(),
            external: Vec::new(),
            uncovered_scopes: vec!["external_unregistered_storage", "remote_execution"],
        },
        started: Instant::now(),
        stopped: false,
        covered_runs: BTreeSet::new(),
        visited_roots: BTreeSet::new(),
        deferred_metadata: BTreeSet::new(),
        incremental: false,
        terminal_owners: Vec::new(),
        parked_owners: Vec::new(),
        remote_owners: Vec::new(),
        sidecar_agents: Vec::new(),
    };
    if !snapshot.complete || snapshot.truncated {
        scan.block("journal", None, "incomplete_journal");
    }
    #[cfg(unix)]
    match global.canonicalize().and_then(|p| open_absolute(&p)) {
        Ok(root) => {
            scan.global(&root);
            scan.durable_roots();
        }
        Err(_) => scan.block("global", None, "unreadable_or_unsafe_root"),
    }
    #[cfg(not(unix))]
    {
        let _ = global;
        scan.block("global", None, "unsupported_platform");
    }
    let _ = scan.budget("inventory");
    for id in std::mem::take(&mut scan.deferred_metadata) {
        if !scan.covered_runs.contains(&id) {
            scan.block(
                "standalone_runs",
                Some(&id.run_id),
                "ownership_not_recorded",
            );
        }
    }
    scan.out
        .owned
        .sort_by(|a, b| (a.collection, &a.target).cmp(&(b.collection, &b.target)));
    scan.out
}

impl Scan<'_> {
    fn block(&mut self, collection: &'static str, target: Option<&str>, reason: &'static str) {
        self.out.complete = false;
        // Never echo arbitrary filenames, prompt content, paths or parser errors.
        let target = target.filter(|s| safe_target(s)).map(str::to_owned);
        if self.out.blockers.len() < MAX_ENTRIES {
            self.out.blockers.push(Blocker {
                collection,
                target,
                reason,
            });
        }
    }

    fn budget(&mut self, collection: &'static str) -> bool {
        if self.stopped {
            return false;
        }
        if self.out.scanned_entries >= MAX_ENTRIES || self.started.elapsed() >= MAX_ELAPSED {
            self.stopped = true;
            self.block(collection, None, "observation_limit");
            return false;
        }
        true
    }

    fn ownership(
        &mut self,
        collection: &'static str,
        target: &str,
        record: &Value,
        kinds: &[&str],
    ) -> bool {
        if !safe_target(target) {
            self.block(collection, None, "invalid_identity");
            return false;
        }
        if record
            .get("managed_ownership_recorded")
            .and_then(Value::as_bool)
            == Some(true)
            && record.get("managed_owner").is_none_or(Value::is_null)
        {
            if !self
                .out
                .external
                .iter()
                .any(|item| item.collection == collection && item.target == target)
            {
                self.out.external.push(ExcludedWork {
                    collection,
                    target: target.into(),
                    reason: "explicit_unowned_origin_unknown",
                });
            }
            // A subprocess can deliberately clear its context, or an older
            // tool adapter can lose it. Explicitly unowned is not proof of an
            // independent external origin and cannot clear a local drain.
            self.block(collection, Some(target), "explicit_unowned_origin_unknown");
            return false;
        }
        let Some(raw) = record.get("managed_owner").filter(|v| !v.is_null()) else {
            self.block(collection, Some(target), "ownership_not_recorded");
            return false;
        };
        let Ok(owner) = serde_json::from_value::<OwnerStamp>(raw.clone()) else {
            self.block(collection, Some(target), "invalid_ownership");
            return false;
        };
        if owner.target != target
            || !kinds.contains(&owner.kind.as_str())
            || !self.snapshot.entries.iter().any(|i| i.owner == owner)
        {
            self.block(
                collection,
                Some(target),
                "ownership_not_in_observed_journal",
            );
            return false;
        }
        // A terminal process intent is not proof that a persisted run finished.
        // Snapshot.entries contains unresolved intents only. If the record
        // remains active after its process intent ended, it stays a blocker.
        if !self
            .out
            .owned
            .iter()
            .any(|v| v.owner == owner && v.collection == collection)
        {
            self.out.owned.push(ObservedWork {
                collection,
                target: target.into(),
                owner,
            });
        }
        true
    }

    #[cfg(all(unix, test))]
    fn global(&mut self, root: &File) {
        for directory in ["sessions", "sessions-archive"] {
            if let Some(dir) = self.optional_dir(root, directory, "sessions") {
                if !self.visit_root(&dir, "sessions") {
                    continue;
                }
                for name in self.names(&dir, "sessions") {
                    let Some(session) = self.required_dir(&dir, &name, "sessions") else {
                        continue;
                    };
                    self.session(&session, &name);
                }
            }
        }
        for (directory, record, collection, kinds) in [
            (
                "runs",
                "run.json",
                "executions",
                &["workflow_run", "agent_run"][..],
            ),
            (
                "runs-archive",
                "run.json",
                "executions",
                &["workflow_run", "agent_run"][..],
            ),
            (
                "agentiflows",
                "agentiflow.json",
                "agentiflows",
                &["agentiflow_run"][..],
            ),
        ] {
            let Some(dir) = self.optional_dir(root, directory, collection) else {
                continue;
            };
            if !self.visit_root(&dir, collection) {
                continue;
            }
            for name in self.names(&dir, collection) {
                // Agentiflow definitions share this directory with run dirs.
                if collection == "agentiflows" && !name.starts_with("af_") {
                    continue;
                }
                let Some(run) = self.required_dir(&dir, &name, collection) else {
                    continue;
                };
                self.execution(&run, &name, record, collection, kinds, 0);
            }
        }
        if let Some(dir) = self.optional_dir(root, "transcripts", "standalone_runs") {
            self.transcripts(&dir);
        }
        if let Some(autoflow) = self.optional_dir(root, "autoflows", "autoflow_workers") {
            if let Some(workers) = self.optional_dir(&autoflow, "workers", "autoflow_workers") {
                for name in self.names(&workers, "autoflow_workers") {
                    if !name.ends_with(".serve.lock") {
                        continue;
                    }
                    let Some(value) = self.json(&workers, &name, "autoflow_workers") else {
                        continue;
                    };
                    // A stale heartbeat or a pid number cannot establish a
                    // producer fence. The lock must be reconciled explicitly.
                    let target = value.get("worker_id").and_then(Value::as_str);
                    self.block("autoflow_workers", target, "producer_lease_not_reconciled");
                }
            }
        }
        self.workspaces(root);
    }

    #[cfg(all(unix, test))]
    fn durable_roots(&mut self) {
        if self.snapshot.storage_roots.len() > MAX_ENTRIES
            || self.snapshot.storage_roots.len() != self.snapshot.total_storage_roots
        {
            self.block("storage_roots", None, "incomplete_root_inventory");
        }
        // Clone only the bounded projection so scans can mutate their counters.
        let roots = self
            .snapshot
            .storage_roots
            .iter()
            .take(MAX_ENTRIES)
            .cloned()
            .collect::<Vec<_>>();
        for root in roots {
            if !self.budget("storage_roots") {
                break;
            }
            self.out.scanned_entries += 1;
            let dir = match open_absolute(&root.path) {
                Ok(dir) => dir,
                Err(_) => {
                    self.block("storage_roots", None, "unreadable_or_unsafe_root");
                    continue;
                }
            };
            match root.kind.as_str() {
                "transcripts" => self.transcripts(&dir),
                "runs" | "agentiflows" => {
                    let is_flow = root.kind == "agentiflows";
                    let collection = if is_flow { "agentiflows" } else { "executions" };
                    if !self.visit_root(&dir, collection) {
                        continue;
                    }
                    for id in self.names(&dir, collection) {
                        if is_flow && !id.starts_with("af_") {
                            continue;
                        }
                        if let Some(run) = self.required_dir(&dir, &id, collection) {
                            self.execution(
                                &run,
                                &id,
                                if is_flow {
                                    "agentiflow.json"
                                } else {
                                    "run.json"
                                },
                                collection,
                                if is_flow {
                                    &["agentiflow_run"]
                                } else {
                                    &["workflow_run", "agent_run"]
                                },
                                0,
                            );
                        }
                    }
                }
                "sessions" => {
                    if !self.visit_root(&dir, "sessions") {
                        continue;
                    }
                    for id in self.names(&dir, "sessions") {
                        if let Some(session) = self.required_dir(&dir, &id, "sessions") {
                            self.session(&session, &id);
                        }
                    }
                }
                "workspace" => {
                    if let Some(project) = self.optional_dir(&dir, ".rupu", "project_transcripts") {
                        if let Some(transcripts) =
                            self.optional_dir(&project, "transcripts", "project_transcripts")
                        {
                            self.transcripts(&transcripts);
                        }
                    }
                }
                "execution" => {
                    let Some(sidecar) = self.json(&dir, "managed-execution.json", "executions")
                    else {
                        continue;
                    };
                    let owner = sidecar
                        .get("owner")
                        .cloned()
                        .and_then(|v| serde_json::from_value::<OwnerStamp>(v).ok());
                    if let Some(owner) = owner {
                        let is_flow = owner.kind == "agentiflow_run";
                        self.execution(
                            &dir,
                            &owner.target,
                            if is_flow {
                                "agentiflow.json"
                            } else {
                                "run.json"
                            },
                            if is_flow { "agentiflows" } else { "executions" },
                            if is_flow {
                                &["agentiflow_run"]
                            } else {
                                &["workflow_run", "agent_run"]
                            },
                            0,
                        );
                    } else {
                        // A previously managed entry overwritten by an external
                        // resume still needs exact record identity to classify.
                        let id = root.path.file_name().and_then(|s| s.to_str());
                        if let Some(id) = id {
                            let is_flow = id.starts_with("af_");
                            self.execution(
                                &dir,
                                id,
                                if is_flow {
                                    "agentiflow.json"
                                } else {
                                    "run.json"
                                },
                                if is_flow { "agentiflows" } else { "executions" },
                                if is_flow {
                                    &["agentiflow_run"]
                                } else {
                                    &["workflow_run", "agent_run"]
                                },
                                0,
                            );
                        } else {
                            self.block("executions", None, "invalid_identity");
                        }
                    }
                }
                "autoflow" => {
                    // Its serve lock represents an ongoing independent producer;
                    // do not infer quiescence from heartbeat/PID heuristics.
                    if let Some(workers) = self.optional_dir(&dir, "workers", "autoflow_workers") {
                        for name in self.names(&workers, "autoflow_workers") {
                            if name.ends_with(".serve.lock") {
                                self.block(
                                    "autoflow_workers",
                                    None,
                                    "producer_lease_not_reconciled",
                                );
                            }
                        }
                    }
                }
                _ => self.block("storage_roots", None, "unsupported_root_kind"),
            }
        }
    }

    #[cfg(unix)]
    fn execution(
        &mut self,
        dir: &File,
        id: &str,
        record: &str,
        collection: &'static str,
        kinds: &[&str],
        depth: usize,
    ) {
        if !self.budget(collection) {
            return;
        }
        if !self.visit_root(dir, "execution") {
            return;
        }
        if depth > 32 {
            self.block(collection, Some(id), "descendant_depth_limit");
            return;
        }
        let mut record_missing = false;
        let mut value = match read_file(dir, record) {
            Ok(bytes) => {
                self.out.inspected_records += 1;
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(value) => Some(value),
                    Err(_) => {
                        self.block(collection, Some(id), "unreadable_record");
                        None
                    }
                }
            }
            // Agent execution entry is published before run.json, which the
            // standalone CLI currently writes only on completion. An exact
            // entry sidecar may classify that admitted work, never its result.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                record_missing = true;
                None
            }
            Err(_) => {
                self.block(collection, Some(id), "unreadable_or_unsafe_record");
                None
            }
        };
        if value
            .as_ref()
            .is_some_and(|v| v.get("id").and_then(Value::as_str) != Some(id))
        {
            self.block(collection, Some(id), "record_identity_mismatch");
        } else if value.as_ref().is_some_and(|v| terminal_run(v, collection)) {
            if self.incremental {
                match read_file(dir, "managed-execution.json") {
                    Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                        Ok(sidecar) if sidecar["schema"] == "rupu.managed_execution.v1" => {
                            if !sidecar["owner"].is_null() {
                                match serde_json::from_value::<OwnerStamp>(sidecar["owner"].clone())
                                {
                                    Ok(owner)
                                        if owner.target == id && owner.kind == "remote_unit" =>
                                    {
                                        self.remote_owners.push(owner);
                                    }
                                    Ok(owner)
                                        if owner.target == id
                                            && kinds.contains(&owner.kind.as_str()) =>
                                    {
                                        self.terminal_owners.push(owner)
                                    }
                                    _ => self.block(
                                        collection,
                                        Some(id),
                                        "invalid_terminal_ownership",
                                    ),
                                }
                            }
                        }
                        _ => self.block(collection, Some(id), "invalid_terminal_ownership"),
                    },
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (), // validated terminal legacy history
                    Err(_) => self.block(collection, Some(id), "unreadable_terminal_ownership"),
                }
            }
            if let Some(key) = value.as_ref().and_then(|v| recorded_metadata_key(v, id)) {
                self.covered_runs.insert(key);
            }
        } else {
            let current = value.get_or_insert_with(|| serde_json::json!({"id": id}));
            if current.get("managed_owner").is_none() {
                if let Some(sidecar) = self.json(dir, "managed-execution.json", collection) {
                    if sidecar.get("schema").and_then(Value::as_str)
                        == Some("rupu.managed_execution.v1")
                    {
                        if let Some(owner) = sidecar.get("owner") {
                            current["managed_owner"] = owner.clone();
                            current["managed_ownership_recorded"] = Value::Bool(true);
                        } else {
                            self.block(collection, Some(id), "missing_ownership_field");
                        }
                    } else {
                        self.block(collection, Some(id), "unsupported_ownership_schema");
                    }
                }
            }
            let parked = if self.incremental
                && collection == "executions"
                && parked_workflow_record(current, id)
            {
                current
                    .get("managed_owner")
                    .cloned()
                    .and_then(|raw| serde_json::from_value::<OwnerStamp>(raw).ok())
                    .filter(|owner| owner.kind == "workflow_run" && owner.target == id)
            } else {
                None
            };
            let remote = if self.incremental && recorded_execution_status(current) {
                current
                    .get("managed_owner")
                    .cloned()
                    .and_then(|raw| serde_json::from_value::<OwnerStamp>(raw).ok())
                    .filter(|owner| owner.kind == "remote_unit" && owner.target == id)
            } else {
                None
            };
            let sidecar_agent = if self.incremental && record_missing && collection == "executions"
            {
                current
                    .get("managed_owner")
                    .cloned()
                    .and_then(|raw| serde_json::from_value::<OwnerStamp>(raw).ok())
                    .filter(|owner| owner.kind == "agent_run" && owner.target == id)
            } else {
                None
            };
            if let Some(owner) = sidecar_agent {
                // Assembled agents need not publish a business run record. Only
                // their exact private terminal receipt may qualify this entry.
                self.sidecar_agents.push(owner);
                if let Some(key) = recorded_metadata_key(current, id) {
                    self.covered_runs.insert(key);
                }
            } else if let Some(owner) = remote {
                // Only exact child/parent private provenance can exclude this
                // mirror. Its process IDs and backend labels are not evidence.
                self.remote_owners.push(owner);
                if let Some(key) = recorded_metadata_key(current, id) {
                    self.covered_runs.insert(key);
                }
            } else if let Some(owner) = parked {
                // This is only a candidate. The incremental scanner must prove
                // the exact archived receipt and storage binding before exposing
                // an action. A returned execution is not a cancelled workflow.
                self.parked_owners.push(owner);
                self.block(
                    "parked_workflows",
                    Some(id),
                    "parked_workflow_requires_cancellation",
                );
                if let Some(key) = recorded_metadata_key(current, id) {
                    self.covered_runs.insert(key);
                }
            } else if self.ownership(collection, id, current, kinds) {
                if let Some(key) = recorded_metadata_key(current, id) {
                    self.covered_runs.insert(key);
                }
            }
        }
        // Incremental traversal owns descendant enumeration in its queue.
        if self.incremental {
            return;
        }
        // A terminal parent never hides an unfinished nested workflow.
        if let Some(sub) = self.optional_dir(dir, "sub", collection) {
            for name in self.names(&sub, collection) {
                if let Some(child) = self.required_dir(&sub, &name, collection) {
                    self.execution(
                        &child,
                        &name,
                        "run.json",
                        "executions",
                        &["workflow_run", "agent_run"],
                        depth + 1,
                    );
                }
            }
        }
    }

    #[cfg(all(unix, test))]
    fn session(&mut self, dir: &File, session_id: &str) {
        let Some(value) = self.json(dir, "session.json", "sessions") else {
            return;
        };
        if value.get("session_id").and_then(Value::as_str) != Some(session_id) {
            self.block("sessions", Some(session_id), "record_identity_mismatch");
            return;
        }
        let mut found_active = false;
        if let Some(runs) = value.get("runs").and_then(Value::as_array) {
            // The file limit bounds allocation; this independently bounds a
            // malicious/abnormal record containing huge numbers of tiny rows.
            if runs.len() > MAX_ENTRIES {
                self.block("sessions", Some(session_id), "record_limit");
            } else {
                for run in runs {
                    if !self.budget("session_turns") {
                        break;
                    }
                    self.out.scanned_entries += 1;
                    if terminal_session_run(run) {
                        if let Some(id) = run.get("run_id").and_then(Value::as_str) {
                            if let Some(key) = recorded_metadata_key(run, id) {
                                self.covered_runs.insert(key);
                            }
                        }
                        continue;
                    }
                    let Some(id) = run.get("run_id").and_then(Value::as_str) else {
                        self.block("sessions", Some(session_id), "invalid_run_identity");
                        continue;
                    };
                    if value.get("active_run_id").and_then(Value::as_str) == Some(id) {
                        found_active = true;
                    }
                    if self.ownership(
                        "session_turns",
                        &format!("{session_id}/{id}"),
                        run,
                        &["session_turn", "session_compaction"],
                    ) {
                        if let Some(key) = recorded_metadata_key(run, id) {
                            self.covered_runs.insert(key);
                        }
                    }
                }
            }
        } else {
            self.block("sessions", Some(session_id), "missing_run_inventory");
        }
        if value.get("active_run_id").is_some_and(|v| !v.is_null()) && !found_active {
            self.block("sessions", Some(session_id), "active_run_not_in_inventory");
        }
        let Some(queue) = self.optional_dir(dir, "queue", "session_queue") else {
            return;
        };
        for name in self.names(&queue, "session_queue") {
            if name.ends_with(".cancelled") {
                continue;
            }
            if !(name.ends_with(".json") || name.ends_with(".processing")) {
                // A .tmp can be an interrupted enqueue; ignoring it would
                // hide the exact publication ambiguity this review guards.
                self.block(
                    "session_queue",
                    Some(session_id),
                    "unresolved_queue_artifact",
                );
                continue;
            }
            let Some(request) = self.json(&queue, &name, "session_queue") else {
                continue;
            };
            let Some(run) = request.get("run_id").and_then(Value::as_str) else {
                self.block("session_queue", Some(session_id), "invalid_run_identity");
                continue;
            };
            self.ownership(
                "session_queue",
                &format!("{session_id}/{run}"),
                &request,
                &["session_turn", "session_compaction"],
            );
        }
    }

    #[cfg(all(unix, test))]
    fn transcripts(&mut self, dir: &File) {
        if !self.visit_root(dir, "transcripts") {
            return;
        }
        for name in self.names(dir, "standalone_runs") {
            let Some(id) = name.strip_suffix(".meta.json") else {
                continue;
            };
            let Some(value) = self.json(dir, &name, "standalone_runs") else {
                continue;
            };
            if value.get("run_id").and_then(Value::as_str) != Some(id) {
                self.block("standalone_runs", Some(id), "record_identity_mismatch");
                continue;
            }
            let Some(key) = metadata_key(dir, id) else {
                self.block("standalone_runs", Some(id), "invalid_transcript_identity");
                continue;
            };
            // An owner field is not a transcript location binding. Require
            // exact directory coverage even when metadata names a known owner.
            if value.get("managed_owner").is_some() {
                self.ownership("standalone_runs", id, &value, &["agent_run"]);
            }
            if !self.covered_runs.contains(&key) {
                self.deferred_metadata.insert(key);
            }
        }
    }

    #[cfg(all(unix, test))]
    fn workspaces(&mut self, root: &File) {
        let Some(registry) = self.optional_dir(root, "workspaces", "workspaces") else {
            return;
        };
        let mut visited = BTreeSet::new();
        for name in self.names(&registry, "workspaces") {
            let Some(id) = name.strip_suffix(".toml") else {
                continue;
            };
            let Some(bytes) = self.bytes(&registry, &name, "workspaces") else {
                continue;
            };
            let value = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|s| toml::from_str::<Value>(s).ok());
            let Some(value) = value else {
                self.block("workspaces", Some(id), "unreadable_record");
                continue;
            };
            if value.get("id").and_then(Value::as_str) != Some(id) {
                self.block("workspaces", Some(id), "record_identity_mismatch");
                continue;
            }
            let Some(path) = value.get("path").and_then(Value::as_str) else {
                self.block("workspaces", Some(id), "missing_workspace_root");
                continue;
            };
            if !visited.insert(path.to_owned()) {
                continue;
            }
            // Workspace records promise canonical paths; do not canonicalize
            // an edited record through a symlink into an unrelated root.
            let workspace = match open_absolute(Path::new(path)) {
                Ok(dir) => dir,
                Err(_) => {
                    self.block("workspaces", Some(id), "unreadable_or_unsafe_root");
                    continue;
                }
            };
            if let Some(project) = self.optional_dir(&workspace, ".rupu", "project_transcripts") {
                if let Some(transcripts) =
                    self.optional_dir(&project, "transcripts", "project_transcripts")
                {
                    self.transcripts(&transcripts);
                }
            }
        }
    }

    #[cfg(unix)]
    fn visit_root(&mut self, dir: &File, kind: &'static str) -> bool {
        use std::os::unix::fs::MetadataExt;
        match dir.metadata() {
            Ok(metadata) => self
                .visited_roots
                .insert((metadata.dev(), metadata.ino(), kind)),
            Err(_) => {
                self.block(kind, None, "unreadable_root_identity");
                false
            }
        }
    }

    #[cfg(unix)]
    fn optional_dir(
        &mut self,
        parent: &File,
        name: &str,
        collection: &'static str,
    ) -> Option<File> {
        if !self.budget(collection) {
            return None;
        }
        match open_dir(parent, name) {
            Ok(dir) => Some(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => {
                self.block(collection, None, "unreadable_or_unsafe_directory");
                None
            }
        }
    }

    #[cfg(unix)]
    fn required_dir(
        &mut self,
        parent: &File,
        name: &str,
        collection: &'static str,
    ) -> Option<File> {
        if !self.budget(collection) {
            return None;
        }
        match open_dir(parent, name) {
            Ok(dir) => Some(dir),
            Err(_) => {
                self.block(collection, Some(name), "unreadable_or_unsafe_directory");
                None
            }
        }
    }

    #[cfg(unix)]
    fn names(&mut self, dir: &File, collection: &'static str) -> Vec<String> {
        let mut names = Vec::new();
        let mut entries = match rustix::fs::Dir::read_from(dir) {
            Ok(entries) => entries,
            Err(_) => {
                self.block(collection, None, "unreadable_directory");
                return names;
            }
        };
        while self.budget(collection) {
            let Some(entry) = entries.next() else { break };
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    self.block(collection, None, "unreadable_directory");
                    break;
                }
            };
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            self.out.scanned_entries += 1;
            match std::str::from_utf8(bytes) {
                Ok(name) => names.push(name.to_owned()),
                Err(_) => self.block(collection, None, "invalid_filename"),
            }
        }
        names.sort();
        names
    }

    #[cfg(unix)]
    fn bytes(&mut self, dir: &File, name: &str, collection: &'static str) -> Option<Vec<u8>> {
        if !self.budget(collection) {
            return None;
        }
        match read_file(dir, name) {
            Ok(bytes) => {
                self.out.inspected_records += 1;
                Some(bytes)
            }
            Err(_) => {
                self.block(collection, None, "unreadable_or_unsafe_record");
                None
            }
        }
    }

    #[cfg(unix)]
    fn json(&mut self, dir: &File, name: &str, collection: &'static str) -> Option<Value> {
        let bytes = self.bytes(dir, name, collection)?;
        match serde_json::from_slice(&bytes) {
            Ok(value) => Some(value),
            Err(_) => {
                self.block(collection, None, "unreadable_record");
                None
            }
        }
    }
}

pub(super) fn safe_target(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'/'))
}

pub(super) fn recorded_execution_status(record: &Value) -> bool {
    matches!(
        record.get("status").and_then(Value::as_str),
        Some(
            "pending"
                | "running"
                | "completed"
                | "failed"
                | "awaiting_approval"
                | "rejected"
                | "cancelled"
                | "paused"
        )
    )
}

pub(super) fn parked_workflow_record(record: &Value, id: &str) -> bool {
    record.get("id").and_then(Value::as_str) == Some(id)
        && matches!(
            record.get("status").and_then(Value::as_str),
            Some("paused" | "awaiting_approval")
        )
        && match record.get("runner_pid") {
            None | Some(Value::Null) => true,
            Some(value) => value
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v != 0)
                .is_some_and(|pid| !rupu_launch::proc::pid_is_running(pid)),
        }
}

pub(super) fn terminal_session_run(record: &Value) -> bool {
    valid_timestamp(record.get("completed_at"))
        && matches!(
            record.get("status").and_then(Value::as_str),
            Some("ok" | "error" | "aborted")
        )
}

pub(super) fn terminal_run(record: &Value, collection: &str) -> bool {
    let timestamp = if collection == "agentiflows" {
        "ended_at"
    } else {
        "finished_at"
    };
    valid_timestamp(record.get(timestamp))
        && matches!(
            record.get("status").and_then(Value::as_str),
            Some("completed" | "failed" | "rejected" | "cancelled")
        )
}

pub(super) fn valid_timestamp(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|v| chrono::DateTime::parse_from_rfc3339(v).is_ok())
}

#[cfg(unix)]
fn open_dir(parent: &File, name: &str) -> io::Result<File> {
    use rustix::fs::{openat, Mode, OFlags};
    if name.contains('/') || name == ".." || name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid directory component",
        ));
    }
    Ok(File::from(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?))
}

#[cfg(unix)]
pub(super) fn open_absolute(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    use std::path::Component;
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "absolute root required",
        ));
    }
    let mut dir = File::from(open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    for component in path.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(name) => {
                let name = name
                    .to_str()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid root"))?;
                dir = open_dir(&dir, name)?;
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid root")),
        }
    }
    Ok(dir)
}

#[cfg(unix)]
pub(super) fn read_file(dir: &File, name: &str) -> io::Result<Vec<u8>> {
    use rustix::fs::{openat, statat, AtFlags, Mode, OFlags};
    use std::{io::Read, os::unix::fs::MetadataExt};
    if name.contains('/') || name == ".." || name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid file component",
        ));
    }
    let file = File::from(openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let before = file.metadata()?;
    if !before.is_file() || before.nlink() != 1 || before.len() > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsafe or oversized record",
        ));
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    let named = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if named.st_ino != before.ino()
        || named.st_dev as u64 != before.dev()
        || bytes.len() as u64 > MAX_FILE_BYTES
        || before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record changed during observation",
        ));
    }
    Ok(bytes)
}

/// One bounded unit used by the multi-poll scanner. Traversal and fingerprints
/// belong to the scanner; these helpers retain the same operator classification.
#[cfg(unix)]
pub(super) enum Unit<'a> {
    Execution { id: &'a str, agentiflow: bool },
    SessionPage { id: &'a str, offset: usize },
    Queue { session: &'a str, file: &'a str },
    Metadata { file: &'a str },
}

#[cfg(unix)]
pub(super) struct Leaf {
    pub observation: Observation,
    pub covered_runs: BTreeSet<MetadataKey>,
    pub deferred_metadata: BTreeSet<MetadataKey>,
    pub terminal_owners: Vec<OwnerStamp>,
    pub parked_owners: Vec<OwnerStamp>,
    pub remote_owners: Vec<OwnerStamp>,
    pub sidecar_agents: Vec<OwnerStamp>,
    pub next_offset: Option<usize>,
}

pub(super) fn empty_observation() -> Observation {
    Observation {
        scope: "managed_instance_recorded_storage",
        complete: true,
        scanned_entries: 0,
        inspected_records: 0,
        owned: Vec::new(),
        blockers: Vec::new(),
        external: Vec::new(),
        uncovered_scopes: vec!["external_unregistered_storage", "remote_execution"],
    }
}

#[cfg(unix)]
pub(super) fn observe_unit(path: &Path, unit: Unit<'_>, snapshot: &Snapshot) -> Leaf {
    let mut scan = Scan {
        snapshot,
        out: empty_observation(),
        started: Instant::now(),
        stopped: false,
        covered_runs: BTreeSet::new(),
        visited_roots: BTreeSet::new(),
        deferred_metadata: BTreeSet::new(),
        incremental: true,
        terminal_owners: Vec::new(),
        parked_owners: Vec::new(),
        remote_owners: Vec::new(),
        sidecar_agents: Vec::new(),
    };
    let mut next_offset = None;
    if let Ok(dir) = open_absolute(path) {
        match unit {
            Unit::Execution { id, agentiflow } => scan.execution(
                &dir,
                id,
                if agentiflow {
                    "agentiflow.json"
                } else {
                    "run.json"
                },
                if agentiflow {
                    "agentiflows"
                } else {
                    "executions"
                },
                if agentiflow {
                    &["agentiflow_run"]
                } else {
                    &["workflow_run", "agent_run"]
                },
                0,
            ),
            Unit::SessionPage { id, offset } => {
                if let Some(value) = scan.json(&dir, "session.json", "sessions") {
                    if value["session_id"].as_str() != Some(id) {
                        scan.block("sessions", Some(id), "record_identity_mismatch");
                    } else if let Some(runs) = value["runs"].as_array() {
                        let active = value["active_run_id"].as_str();
                        if active.is_some_and(|active| {
                            !runs.iter().any(|r| {
                                r["run_id"].as_str() == Some(active) && !terminal_session_run(r)
                            })
                        }) {
                            scan.block("sessions", Some(id), "active_run_not_in_inventory");
                        }
                        // A single record is size-bounded; page its rows rather
                        // than imposing the old thousand-turn history ceiling.
                        let end = offset.saturating_add(256).min(runs.len());
                        for run in runs.iter().take(end).skip(offset) {
                            scan.out.scanned_entries += 1;
                            let Some(run_id) = run["run_id"].as_str() else {
                                scan.block("sessions", Some(id), "invalid_run_identity");
                                continue;
                            };
                            if !safe_target(run_id) || run_id.len() > 256 || run_id.contains('/') {
                                scan.block("sessions", Some(id), "invalid_run_identity");
                                continue;
                            }
                            if terminal_session_run(run) {
                                if let Some(owner) =
                                    run.get("managed_owner").filter(|v| !v.is_null())
                                {
                                    match serde_json::from_value::<OwnerStamp>(owner.clone()) {
                                        Ok(owner)
                                            if owner.target == format!("{id}/{run_id}")
                                                && matches!(
                                                    owner.kind.as_str(),
                                                    "session_turn" | "session_compaction"
                                                ) =>
                                        {
                                            scan.terminal_owners.push(owner)
                                        }
                                        _ => scan.block(
                                            "sessions",
                                            Some(id),
                                            "invalid_terminal_ownership",
                                        ),
                                    }
                                }
                                if let Some(key) = recorded_metadata_key(run, run_id) {
                                    scan.covered_runs.insert(key);
                                }
                            } else if scan.ownership(
                                "session_turns",
                                &format!("{id}/{run_id}"),
                                run,
                                &["session_turn", "session_compaction"],
                            ) {
                                if let Some(key) = recorded_metadata_key(run, run_id) {
                                    scan.covered_runs.insert(key);
                                }
                            }
                        }
                        if end < runs.len() {
                            next_offset = Some(end);
                        }
                    } else {
                        scan.block("sessions", Some(id), "missing_run_inventory");
                    }
                }
            }
            Unit::Queue { session, file } => {
                if let Some(value) = scan.json(&dir, file, "session_queue") {
                    if let Some(id) = value["run_id"].as_str() {
                        scan.ownership(
                            "session_queue",
                            &format!("{session}/{id}"),
                            &value,
                            &["session_turn", "session_compaction"],
                        );
                    } else {
                        scan.block("session_queue", Some(session), "invalid_run_identity");
                    }
                }
            }
            Unit::Metadata { file } => {
                let id = file.strip_suffix(".meta.json").unwrap_or("");
                if let Some(value) = scan.json(&dir, file, "standalone_runs") {
                    if value["run_id"].as_str() != Some(id) {
                        scan.block("standalone_runs", Some(id), "record_identity_mismatch");
                    } else {
                        if value.get("managed_owner").is_some() {
                            scan.ownership("standalone_runs", id, &value, &["agent_run"]);
                        }
                        if let Some(key) = metadata_key(&dir, id) {
                            scan.deferred_metadata.insert(key);
                        } else {
                            scan.block("standalone_runs", Some(id), "invalid_transcript_identity");
                        }
                    }
                }
            }
        }
    } else {
        scan.block("storage_roots", None, "unreadable_or_unsafe_root");
    }
    Leaf {
        observation: scan.out,
        covered_runs: scan.covered_runs,
        deferred_metadata: scan.deferred_metadata,
        terminal_owners: scan.terminal_owners,
        parked_owners: scan.parked_owners,
        remote_owners: scan.remote_owners,
        sidecar_agents: scan.sidecar_agents,
        next_offset,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rupu_runtime::managed_work::{IntentRecord, IntentState, StorageRoot};
    use serde_json::json;
    use std::{fs, path::PathBuf};

    fn snapshot(owners: &[OwnerStamp]) -> Snapshot {
        Snapshot {
            schema: "rupu.managed_work.v1".into(),
            instance_id: "instance_test".into(),
            generation: 1,
            launch_id: "launch_test".into(),
            fenced: true,
            revision: 1,
            entries: owners
                .iter()
                .cloned()
                .map(|owner| IntentRecord {
                    owner,
                    state: IntentState::Running,
                    pid: None,
                    supervisor_pid: None,
                    observation_blocker: None,
                    outcome: None,
                    cancel_requested: false,
                    storage_roots: Vec::new(),
                })
                .collect(),
            total_unresolved: owners.len(),
            terminal_count: 0,
            remote_entries: Vec::new(),
            total_remote_unresolved: 0,
            remote_complete: true,
            remote_truncated: false,
            storage_roots: Vec::new(),
            total_storage_roots: 0,
            complete: true,
            truncated: false,
        }
    }

    fn owner(kind: &str, target: &str) -> OwnerStamp {
        OwnerStamp {
            instance_id: "instance_test".into(),
            generation: 1,
            launch_id: "launch_test".into(),
            intent_id: "intent_test".into(),
            parent_intent: None,
            continuation_of: None,
            kind: kind.into(),
            target: target.into(),
        }
    }

    fn write(root: &Path, name: &str, value: Value) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn sidecar(root: &Path, directory: &str, owner: Option<&OwnerStamp>) {
        write(
            root,
            &format!("{directory}/managed-execution.json"),
            json!({
                "schema": "rupu.managed_execution.v1", "owner": owner,
            }),
        );
    }

    #[test]
    fn owned_queue_and_turn_are_exactly_classified_without_prompt_content() {
        let tmp = tempfile::tempdir().unwrap();
        let owned = owner("session_turn", "ses_one/run_one");
        write(
            tmp.path(),
            "sessions/ses_one/session.json",
            json!({
                "session_id":"ses_one", "active_run_id":"run_one", "runs":[{
                    "run_id":"run_one", "managed_owner":owned, "prompt":"SECRET_TEST_PROMPT"
                }]
            }),
        );
        write(
            tmp.path(),
            "sessions/ses_one/queue/request_one.json",
            json!({
                "version":5, "run_id":"run_one", "managed_owner":owned, "prompt":"SECRET_TEST_PROMPT"
            }),
        );
        let result = observe(tmp.path(), &snapshot(&[owned]));
        assert!(result.complete, "{:?}", result.blockers);
        assert_eq!(result.owned.len(), 2);
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("SECRET_TEST_PROMPT"));
    }

    #[test]
    fn explicit_unowned_turn_and_legacy_null_both_block_drain() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "sessions/ses_one/session.json",
            json!({
                "version":9, "session_id":"ses_one", "runs":[
                    {"run_id":"run_external", "managed_ownership_recorded":true},
                    {"run_id":"run_legacy", "managed_owner":null}
                ]
            }),
        );
        let result = observe(tmp.path(), &snapshot(&[]));
        assert!(!result.complete);
        assert_eq!(result.external.len(), 1);
        assert_eq!(result.external[0].target, "ses_one/run_external");
        assert!(result
            .blockers
            .iter()
            .any(|b| b.target.as_deref() == Some("ses_one/run_external")
                && b.reason == "explicit_unowned_origin_unknown"));
        assert!(result
            .blockers
            .iter()
            .any(|b| b.target.as_deref() == Some("ses_one/run_legacy")));
    }

    #[test]
    fn explicit_unowned_pending_queue_cannot_clear_local_drain() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "sessions/ses_one/session.json",
            json!({
                "session_id":"ses_one", "runs":[]
            }),
        );
        write(
            tmp.path(),
            "sessions/ses_one/queue/request_one.json",
            json!({
                "version":5, "run_id":"run_external", "managed_ownership_recorded":true,
                "managed_owner":null
            }),
        );
        let result = observe(tmp.path(), &snapshot(&[]));
        assert!(!result.complete);
        assert_eq!(result.external.len(), 1);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.collection == "session_queue"
                && b.reason == "explicit_unowned_origin_unknown"));
    }

    #[test]
    fn matching_target_or_process_owner_is_not_execution_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let process = owner("workflow_process", "run_one");
        write(
            tmp.path(),
            "runs/run_one/run.json",
            json!({"id":"run_one","status":"running"}),
        );
        sidecar(tmp.path(), "runs/run_one", Some(&process));
        let result = observe(tmp.path(), &snapshot(&[process]));
        assert!(!result.complete);
        assert!(result.owned.is_empty());
        assert!(result
            .blockers
            .iter()
            .any(|b| b.reason == "ownership_not_in_observed_journal"));
    }

    #[test]
    fn actual_execution_sidecar_classifies_entry_but_not_unbound_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let owned = owner("agent_run", "run_one");
        sidecar(tmp.path(), "runs/run_one", Some(&owned));
        write(
            tmp.path(),
            "transcripts/run_one.meta.json",
            json!({"run_id":"run_one", "pid":42}),
        );
        let result = observe(tmp.path(), &snapshot(&[owned]));
        assert!(!result.complete);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.reason == "ownership_not_recorded"));
        assert_eq!(result.owned.len(), 1);
    }

    #[test]
    fn terminal_parent_does_not_hide_unknown_nested_execution() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "runs/run_parent/run.json",
            json!({
                "id":"run_parent","status":"completed","finished_at":"2026-11-18T00:00:00Z"
            }),
        );
        write(
            tmp.path(),
            "runs/run_parent/sub/run_child/run.json",
            json!({
                "id":"run_child","status":"running"
            }),
        );
        let result = observe(tmp.path(), &snapshot(&[]));
        assert!(!result.complete);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.target.as_deref() == Some("run_child")));
    }

    #[test]
    fn recorded_terminal_run_covers_metadata_but_unproven_status_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "runs/run_one/run.json",
            json!({
                "id":"run_one","status":"completed","finished_at":"2026-11-18T00:00:00Z", "transcript_dir":tmp.path().canonicalize().unwrap().join("transcripts")
            }),
        );
        write(
            tmp.path(),
            "transcripts/run_one.meta.json",
            json!({"run_id":"run_one"}),
        );
        assert!(observe(tmp.path(), &snapshot(&[])).complete);
        write(
            tmp.path(),
            "runs/run_one/run.json",
            json!({
                "id":"run_one","status":"completed","finished_at":"not-a-timestamp"
            }),
        );
        assert!(!observe(tmp.path(), &snapshot(&[])).complete);
    }

    #[test]
    fn explicit_unowned_resume_is_distinct_from_missing_but_still_blocks_drain() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "runs/run_one/run.json",
            json!({"id":"run_one","status":"running"}),
        );
        sidecar(tmp.path(), "runs/run_one", None);
        let result = observe(tmp.path(), &snapshot(&[]));
        assert!(!result.complete);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.reason == "explicit_unowned_origin_unknown"));
        assert_eq!(result.external.len(), 1);
        fs::remove_file(tmp.path().join("runs/run_one/managed-execution.json")).unwrap();
        assert!(!observe(tmp.path(), &snapshot(&[])).complete);
    }

    #[test]
    fn durable_unregistered_transcript_root_is_observed_and_not_silently_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        write(
            elsewhere.path(),
            "run_unknown.meta.json",
            json!({"run_id":"run_unknown"}),
        );
        let mut journal = snapshot(&[]);
        journal.storage_roots = vec![StorageRoot {
            kind: "transcripts".into(),
            path: elsewhere.path().canonicalize().unwrap(),
        }];
        journal.total_storage_roots = 1;
        let result = observe(tmp.path(), &journal);
        assert!(!result.complete);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.target.as_deref() == Some("run_unknown")));
    }

    #[test]
    fn stale_registered_workspace_and_truncated_journal_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("workspaces")).unwrap();
        let missing = tmp.path().join("missing");
        let text =
            toml::to_string(&json!({"id":"ws_one", "path":missing.to_str().unwrap()})).unwrap();
        fs::write(tmp.path().join("workspaces/ws_one.toml"), text).unwrap();
        let result = observe(tmp.path(), &snapshot(&[]));
        assert!(!result.complete);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.reason == "unreadable_or_unsafe_root"));
        let mut journal = snapshot(&[]);
        journal.truncated = true;
        assert!(!observe(tmp.path(), &journal).complete);
    }

    #[test]
    fn directory_record_symlinks_hardlinks_and_large_files_are_not_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(
            outside.path(),
            "run_one/run.json",
            json!({"id":"run_one","status":"running"}),
        );
        symlink(outside.path(), tmp.path().join("runs")).unwrap();
        assert!(!observe(tmp.path(), &snapshot(&[])).complete);
        fs::remove_file(tmp.path().join("runs")).unwrap();
        fs::create_dir_all(tmp.path().join("runs/run_one")).unwrap();
        let record = tmp.path().join("runs/run_one/run.json");
        symlink(outside.path().join("run_one/run.json"), &record).unwrap();
        assert!(!observe(tmp.path(), &snapshot(&[])).complete);
        fs::remove_file(&record).unwrap();
        fs::hard_link(outside.path().join("run_one/run.json"), &record).unwrap();
        assert!(!observe(tmp.path(), &snapshot(&[])).complete);
        fs::remove_file(&record).unwrap();
        fs::File::create(&record)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        assert!(!observe(tmp.path(), &snapshot(&[])).complete);
    }

    #[test]
    fn enumeration_limit_never_reports_empty_complete_inventory() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("transcripts")).unwrap();
        for i in 0..=MAX_ENTRIES {
            fs::write(
                tmp.path().join(format!("transcripts/ignored_{i}.jsonl")),
                b"",
            )
            .unwrap();
        }
        let result = observe(tmp.path(), &snapshot(&[]));
        assert!(!result.complete);
        assert_eq!(result.scanned_entries, MAX_ENTRIES);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.reason == "observation_limit"));
    }

    #[test]
    fn escaped_root_components_and_missing_root_projection_are_blockers() {
        let tmp = tempfile::tempdir().unwrap();
        let mut journal = snapshot(&[]);
        journal.storage_roots = vec![StorageRoot {
            kind: "transcripts".into(),
            path: PathBuf::from("/tmp/../tmp"),
        }];
        journal.total_storage_roots = 2;
        let result = observe(tmp.path(), &journal);
        assert!(!result.complete);
        assert!(result
            .blockers
            .iter()
            .any(|b| b.reason == "incomplete_root_inventory"));
        assert!(result
            .blockers
            .iter()
            .any(|b| b.reason == "unreadable_or_unsafe_root"));
    }
}

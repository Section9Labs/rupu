//! Incremental qualification of recorded managed storage. Progress is cached,
//! not permission to stop. A completed receipt still requires the same fenced
//! journal epoch AND complete admission coverage/target-reuse protection.
//! Fingerprint validation detects changes; it is not a lock on arbitrary writers.
use super::managed_drain_observation::{self as observe, Blocker, Observation, Unit};
use rupu_runtime::managed_work::{Context, IntentState, OwnerStamp, Snapshot, StorageRoot};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

const MAX_ITEMS: usize = 100_000;
const MAX_PATH_BYTES: usize = 8 * 1024 * 1024;
const MAX_OUTPUT: usize = 1000;
const ADVANCE_TARGET: usize = 256;
const ADVANCE_TIME: Duration = Duration::from_secs(2);
const BLOCKED_RECHECK_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    instance: String,
    generation: u64,
    launch: String,
    revision: u64,
    fenced: bool,
    roots: Vec<StorageRoot>,
    global: PathBuf,
    invalidation: u64,
}
impl Key {
    fn new(context: &Context, snapshot: &Snapshot, invalidation: u64) -> Self {
        Self {
            instance: snapshot.instance_id.clone(),
            generation: snapshot.generation,
            launch: snapshot.launch_id.clone(),
            revision: snapshot.revision,
            fenced: snapshot.fenced,
            roots: snapshot.storage_roots.clone(),
            global: context.global_dir.clone(),
            invalidation,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    WaitingForFence,
    WaitingForSettlement,
    Scanning,
    Revalidating,
    Complete,
    Blocked,
    Invalidated,
    Busy,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Qualification {
    pub schema: &'static str,
    pub scope: &'static str,
    pub phase: Phase,
    pub processed_items: usize,
    pub work_this_advance: usize,
    pub pending_items: usize,
    pub validated_items: usize,
    pub receipt: Option<String>,
    pub revision: u64,
    /// Always true: traversal, immutable receipts, and fingerprints alone do
    /// not prove that an uninstrumented writer cannot create service work.
    pub requires_fenced_producer_barrier: bool,
    pub observation: Observation,
}

#[derive(Default)]
pub(crate) struct Cache {
    state: Mutex<Option<Scan>>,
    invalidation: AtomicU64,
}

impl Cache {
    pub(crate) fn advance(&self, context: &Context, snapshot: &Snapshot) -> Qualification {
        let Ok(mut held) = self.state.try_lock() else {
            return waiting(snapshot, Phase::Busy);
        };
        if !snapshot.fenced {
            *held = None;
            return waiting(snapshot, Phase::WaitingForFence);
        }
        if snapshot.total_unresolved != 0 {
            *held = None;
            return waiting(snapshot, Phase::WaitingForSettlement);
        }
        if !snapshot.complete
            || snapshot.truncated
            || snapshot.storage_roots.len() != snapshot.total_storage_roots
        {
            *held = None;
            let mut result = waiting(snapshot, Phase::Blocked);
            result.observation.blockers.push(Blocker {
                collection: "journal",
                target: None,
                reason: "incomplete_journal",
            });
            return result;
        }
        let key = Key::new(context, snapshot, self.invalidation.load(Ordering::Acquire));
        if held.as_ref().is_none_or(|state| {
            state.key != key
                || state.phase == Phase::Blocked
                    && state
                        .completed_at
                        .is_some_and(|at| at.elapsed() > BLOCKED_RECHECK_DELAY)
        }) {
            *held = Some(Scan::new(key));
        }
        let scan = held.as_mut().unwrap();
        let work = scan.advance(context, snapshot);
        if scan.key.invalidation != self.invalidation.load(Ordering::Acquire) {
            scan.invalidate();
        }
        let result = scan.response(work);
        if scan.phase == Phase::Invalidated {
            *held = None;
        }
        result
    }

    /// Discard qualification after an authoritative artifact mutation, including
    /// parked cancellation which need not change the execution journal. This is
    /// nonblocking and does not acquire the cache or admission lock.
    pub(crate) fn invalidate(&self) {
        self.invalidation.fetch_add(1, Ordering::AcqRel);
    }

    /// Pure cache lookup for the exact fenced-revision stop guard. No files,
    /// journal locks, archive proofs, or producer APIs are touched here.
    pub(crate) fn completed_receipt(
        &self,
        context: &Context,
        snapshot: &Snapshot,
    ) -> Option<String> {
        let state = self.state.try_lock().ok()?;
        let scan = state.as_ref()?;
        if snapshot.fenced
            && snapshot.complete
            && !snapshot.truncated
            && snapshot.total_unresolved == 0
            && snapshot.storage_roots.len() == snapshot.total_storage_roots
            && scan.key == Key::new(context, snapshot, self.invalidation.load(Ordering::Acquire))
            && scan.phase == Phase::Complete
            && scan.observation.complete
            && scan.observation.blockers.is_empty()
            && scan.observation.owned.is_empty()
        {
            scan.receipt.clone()
        } else {
            None
        }
    }

    /// This validates the cache binding, not producer coverage or arbitrary
    /// filesystem writers. The caller must hold its fenced admission guard.
    pub(crate) fn receipt_is_current(
        &self,
        context: &Context,
        snapshot: &Snapshot,
        receipt: &str,
    ) -> bool {
        self.completed_receipt(context, snapshot).as_deref() == Some(receipt)
    }
}

fn waiting(snapshot: &Snapshot, phase: Phase) -> Qualification {
    let mut observation = observe::empty_observation();
    observation.complete = false;
    Qualification {
        schema: "rupu.managed_drain_qualification.v1",
        scope: "recorded_managed_instance",
        phase,
        processed_items: 0,
        work_this_advance: 0,
        pending_items: 0,
        validated_items: 0,
        receipt: None,
        revision: snapshot.revision,
        requires_fenced_producer_barrier: true,
        observation,
    }
}

#[derive(Clone, Debug)]
enum Collection {
    Runs,
    Agentiflows,
    Sessions,
    Transcripts,
    Queue(String),
    Workspaces,
    Workers,
}
#[derive(Debug)]
enum Job {
    Collection(PathBuf, Collection, usize),
    Execution(PathBuf, String, bool, usize),
    Session(PathBuf, String, usize),
    Queue(PathBuf, String, String),
    Metadata(PathBuf, String),
    Workspace(PathBuf, String),
    Project(PathBuf),
    Worker(PathBuf, String),
}
impl Job {
    fn path_bytes(&self) -> usize {
        match self {
            Self::Collection(path, _, _) | Self::Project(path) => path.as_os_str().len(),
            Self::Execution(path, id, _, _)
            | Self::Session(path, id, _)
            | Self::Metadata(path, id)
            | Self::Workspace(path, id)
            | Self::Worker(path, id) => path.as_os_str().len() + id.len(),
            Self::Queue(path, session, file) => path.as_os_str().len() + session.len() + file.len(),
        }
    }
}

fn owner_bytes(owner: &OwnerStamp) -> usize {
    owner.instance_id.len()
        + owner.launch_id.len()
        + owner.intent_id.len()
        + owner.target.len()
        + owner.kind.len()
        + owner.parent_intent.as_ref().map_or(0, String::len)
        + owner.continuation_of.as_ref().map_or(0, String::len)
}

struct Cursor {
    _directory: File,
    entries: rustix::fs::Dir,
    path: PathBuf,
    kind: Collection,
    depth: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Fingerprint {
    Missing,
    Present {
        device: u64,
        inode: u64,
        size: u64,
        modified: i64,
        modified_ns: i64,
        changed: i64,
        changed_ns: i64,
        directory: bool,
    },
}
fn fingerprint(path: &Path) -> io::Result<Fingerprint> {
    use rustix::fs::{openat, Mode, OFlags};
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("invalid observation path"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("invalid observation path"))?;
    let parent = match observe::open_absolute(parent) {
        Ok(parent) => parent,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Fingerprint::Missing),
        Err(e) => return Err(e),
    };
    let file = match openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(e) if e == rustix::io::Errno::NOENT => return Ok(Fingerprint::Missing),
        Err(e) => return Err(e.into()),
    };
    let m = file.metadata()?;
    if !(m.is_dir() || m.is_file() && m.nlink() == 1) {
        return Err(io::Error::other("unsafe observation path"));
    }
    Ok(Fingerprint::Present {
        device: m.dev(),
        inode: m.ino(),
        size: m.len(),
        modified: m.mtime(),
        modified_ns: m.mtime_nsec(),
        changed: m.ctime(),
        changed_ns: m.ctime_nsec(),
        directory: m.is_dir(),
    })
}

struct Scan {
    key: Key,
    phase: Phase,
    jobs: VecDeque<Job>,
    proof_jobs: VecDeque<OwnerStamp>,
    parked: BTreeMap<String, Option<PathBuf>>,
    remote_mirrors: BTreeMap<String, Option<PathBuf>>,
    sidecar_agents: BTreeMap<String, Option<PathBuf>>,
    cursor: Option<Cursor>,
    visited: BTreeSet<(PathBuf, String)>,
    proofs: Vec<(PathBuf, Fingerprint)>,
    proof_index: BTreeMap<PathBuf, usize>,
    external_mutable: BTreeSet<PathBuf>,
    path_bytes: usize,
    identifier_bytes: usize,
    processed: usize,
    validated: usize,
    covered: BTreeSet<observe::MetadataKey>,
    deferred: BTreeSet<observe::MetadataKey>,
    observation: Observation,
    receipt: Option<String>,
    completed_at: Option<Instant>,
    retry_later: bool,
}
impl Scan {
    fn new(key: Key) -> Self {
        let mut state = Self {
            key,
            phase: Phase::Scanning,
            jobs: VecDeque::new(),
            proof_jobs: VecDeque::new(),
            parked: BTreeMap::new(),
            remote_mirrors: BTreeMap::new(),
            sidecar_agents: BTreeMap::new(),
            cursor: None,
            visited: BTreeSet::new(),
            proofs: Vec::new(),
            proof_index: BTreeMap::new(),
            external_mutable: BTreeSet::new(),
            path_bytes: 0,
            identifier_bytes: 0,
            processed: 0,
            validated: 0,
            covered: BTreeSet::new(),
            deferred: BTreeSet::new(),
            observation: observe::empty_observation(),
            receipt: None,
            completed_at: None,
            retry_later: false,
        };
        let global = state.key.global.clone();
        for (name, kind) in [
            ("runs", Collection::Runs),
            ("runs-archive", Collection::Runs),
            ("agentiflows", Collection::Agentiflows),
            ("sessions", Collection::Sessions),
            ("sessions-archive", Collection::Sessions),
            ("transcripts", Collection::Transcripts),
            ("workspaces", Collection::Workspaces),
        ] {
            state
                .jobs
                .push_back(Job::Collection(global.join(name), kind, 0));
        }
        state.jobs.push_back(Job::Collection(
            global.join("autoflows/workers"),
            Collection::Workers,
            0,
        ));
        for root in state.key.roots.clone() {
            match root.kind.as_str() {
                "runs" => state
                    .jobs
                    .push_back(Job::Collection(root.path, Collection::Runs, 0)),
                "agentiflows" => {
                    state
                        .jobs
                        .push_back(Job::Collection(root.path, Collection::Agentiflows, 0))
                }
                "sessions" => {
                    state
                        .jobs
                        .push_back(Job::Collection(root.path, Collection::Sessions, 0))
                }
                "transcripts" => {
                    state
                        .jobs
                        .push_back(Job::Collection(root.path, Collection::Transcripts, 0))
                }
                "workspace" => state.jobs.push_back(Job::Project(root.path)),
                "autoflow" => state.jobs.push_back(Job::Collection(
                    root.path.join("workers"),
                    Collection::Workers,
                    0,
                )),
                "execution" => {
                    if let Some(id) = root
                        .path
                        .file_name()
                        .and_then(|v| v.to_str())
                        .map(str::to_owned)
                    {
                        let flow = id.starts_with("af_");
                        state.jobs.push_back(Job::Execution(root.path, id, flow, 0));
                    } else {
                        state.block("storage_roots", None, "invalid_identity");
                    }
                }
                _ => state.block("storage_roots", None, "unsupported_root_kind"),
            }
        }
        state
    }

    fn block(&mut self, collection: &'static str, target: Option<&str>, reason: &'static str) {
        self.observation.complete = false;
        if self.observation.blockers.len() < MAX_OUTPUT {
            self.observation.blockers.push(Blocker {
                collection,
                target: target
                    .filter(|v| observe::safe_target(v))
                    .map(str::to_owned),
                reason,
            });
        }
    }
    fn remember(&mut self, path: &Path) -> bool {
        let stamp = match fingerprint(path) {
            Ok(stamp) => stamp,
            Err(_) => {
                self.block("storage_roots", None, "unreadable_or_unsafe_record");
                return false;
            }
        };
        if let Some(index) = self.proof_index.get(path) {
            if self.proofs[*index].1 != stamp {
                self.invalidate();
                return false;
            }
        } else {
            self.path_bytes = self.path_bytes.saturating_add(path.as_os_str().len());
            if self.proofs.len() >= MAX_ITEMS || self.path_bytes > MAX_PATH_BYTES {
                self.block("inventory", None, "qualification_capacity");
                self.phase = Phase::Blocked;
                return false;
            }
            self.proof_index.insert(path.to_owned(), self.proofs.len());
            self.proofs.push((path.to_owned(), stamp));
        }
        true
    }
    fn invalidate(&mut self) {
        self.phase = Phase::Invalidated;
        self.receipt = None;
        self.block("inventory", None, "observation_changed");
    }
    fn merge_leaf(&mut self, _context: &Context, leaf: observe::Leaf) -> usize {
        let work = leaf.observation.scanned_entries + leaf.observation.inspected_records + 1;
        for owner in leaf
            .terminal_owners
            .into_iter()
            .chain(leaf.parked_owners)
            .chain(leaf.remote_owners)
            .chain(leaf.sidecar_agents)
        {
            self.proof_jobs.push_back(owner);
        }
        self.observation.complete &= leaf.observation.complete;
        self.observation.scanned_entries += leaf.observation.scanned_entries;
        self.observation.inspected_records += leaf.observation.inspected_records;
        let room = MAX_OUTPUT.saturating_sub(self.observation.owned.len());
        self.observation
            .owned
            .extend(leaf.observation.owned.into_iter().take(room));
        let room = MAX_OUTPUT.saturating_sub(self.observation.external.len());
        self.observation
            .external
            .extend(leaf.observation.external.into_iter().take(room));
        let room = MAX_OUTPUT.saturating_sub(self.observation.blockers.len());
        self.observation
            .blockers
            .extend(leaf.observation.blockers.into_iter().take(room));
        self.processed = self
            .processed
            .saturating_add(leaf.observation.scanned_entries);
        for key in leaf.covered_runs {
            self.cover_metadata(key);
        }
        for id in leaf.deferred_metadata {
            if !self.covered.contains(&id) && !self.deferred.contains(&id) {
                if !self.reserve_identifier(&id) {
                    break;
                }
                self.deferred.insert(id);
            }
        }
        work
    }
    fn cover_metadata(&mut self, key: observe::MetadataKey) {
        if self.deferred.remove(&key) {
            self.identifier_bytes = self.identifier_bytes.saturating_sub(key.stored_bytes());
        }
        if !self.covered.contains(&key) && self.reserve_identifier(&key) {
            self.covered.insert(key);
        }
    }
    fn reserve_identifier(&mut self, id: &observe::MetadataKey) -> bool {
        if self.identifier_bytes.saturating_add(id.stored_bytes()) > MAX_PATH_BYTES
            || self.covered.len() + self.deferred.len() >= MAX_ITEMS
        {
            self.block("inventory", None, "qualification_capacity");
            self.phase = Phase::Blocked;
            return false;
        }
        self.identifier_bytes += id.stored_bytes();
        true
    }
    fn advance(&mut self, context: &Context, snapshot: &Snapshot) -> usize {
        let started = Instant::now();
        let mut work = 0;
        self.retry_later = false;
        while work < ADVANCE_TARGET && started.elapsed() < ADVANCE_TIME {
            if self.phase == Phase::Revalidating {
                if self.validated < self.proofs.len() {
                    let (path, stamp) = &self.proofs[self.validated];
                    if !self.external_mutable.contains(path)
                        && fingerprint(path).ok().as_ref() != Some(stamp)
                    {
                        self.invalidate();
                        break;
                    }
                    self.validated += 1;
                    work += 1;
                    continue;
                }
                match context.snapshot(1) {
                    Ok(current)
                        if Key::new(context, &current, self.key.invalidation) == self.key
                            && current.total_unresolved == 0
                            && current.complete =>
                    {
                        self.phase = if self.observation.complete
                            && self.observation.blockers.is_empty()
                            && self.observation.owned.is_empty()
                        {
                            Phase::Complete
                        } else {
                            Phase::Blocked
                        };
                        self.completed_at = Some(Instant::now());
                        if self.phase == Phase::Complete {
                            self.receipt = Some(format!("drain_{}", ulid::Ulid::new()));
                            self.completed_at = Some(Instant::now());
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                    _ => self.invalidate(),
                }
                break;
            }
            if self.phase != Phase::Scanning {
                break;
            }
            if self.processed >= MAX_ITEMS || self.jobs.len() > MAX_ITEMS {
                self.block("inventory", None, "qualification_capacity");
                self.phase = Phase::Blocked;
                break;
            }
            if self.cursor.is_some() {
                work += self.cursor_step();
                self.processed += 1;
                continue;
            }
            let Some(job) = self.jobs.pop_front() else {
                if !self.proof_jobs.is_empty() {
                    let checked = self.check_proofs(context);
                    work += checked;
                    self.processed += checked;
                    if self.retry_later {
                        break;
                    }
                    continue;
                }
                for id in std::mem::take(&mut self.deferred) {
                    if !self.covered.contains(&id) {
                        self.block(
                            "standalone_runs",
                            Some(&id.run_id),
                            "ownership_not_recorded",
                        );
                    }
                }
                self.phase = Phase::Revalidating;
                continue;
            };
            work += self.run_job(context, snapshot, job);
            self.processed += 1;
            if self.retry_later {
                break;
            }
        }
        let pending_bytes = self.jobs.iter().map(Job::path_bytes).sum::<usize>()
            + self.proof_jobs.iter().map(owner_bytes).sum::<usize>()
            + self
                .parked
                .iter()
                .map(|(id, path)| id.len() + path.as_ref().map_or(0, |p| p.as_os_str().len()))
                .sum::<usize>();
        let pending_bytes = pending_bytes
            + self
                .remote_mirrors
                .iter()
                .map(|(id, path)| id.len() + path.as_ref().map_or(0, |p| p.as_os_str().len()))
                .sum::<usize>();
        let pending_bytes = pending_bytes
            + self
                .sidecar_agents
                .iter()
                .map(|(id, path)| id.len() + path.as_ref().map_or(0, |p| p.as_os_str().len()))
                .sum::<usize>();
        let pending_bytes = pending_bytes
            + self
                .external_mutable
                .iter()
                .map(|p| p.as_os_str().len())
                .sum::<usize>();
        if pending_bytes > MAX_PATH_BYTES {
            self.block("inventory", None, "qualification_capacity");
            self.phase = Phase::Blocked;
        }
        // A changed managed epoch invalidates progress even before revalidation.
        // A short read-lock collision merely pauses progress; it is not evidence
        // that a proof disappeared or that a new execution was admitted.
        if !matches!(self.phase, Phase::Invalidated | Phase::Blocked) {
            match context.snapshot(1) {
                Ok(current)
                    if Key::new(context, &current, self.key.invalidation) == self.key
                        && current.total_unresolved == 0 =>
                {
                    ()
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                _ => self.invalidate(),
            }
        }
        work
    }
    fn check_proofs(&mut self, context: &Context) -> usize {
        let count = self.proof_jobs.len().min(64);
        let batch = self.proof_jobs.drain(..count).collect::<Vec<_>>();
        let mut ids = batch
            .iter()
            .map(|owner| owner.intent_id.clone())
            .collect::<Vec<_>>();
        for owner in &batch {
            if self.remote_mirrors.contains_key(&owner.intent_id) {
                if let Some(parent) = &owner.parent_intent {
                    ids.push(parent.clone());
                }
            }
        }
        match context.intent_records(&ids) {
            Ok(records) if records.len() == ids.len() => {
                let records = records
                    .into_iter()
                    .map(|record| (record.owner.intent_id.clone(), record))
                    .collect::<BTreeMap<_, _>>();
                for owner in &batch {
                    let Some(record) = records.get(&owner.intent_id) else {
                        self.block(
                            "history",
                            Some(&owner.target),
                            "terminal_managed_proof_unavailable",
                        );
                        continue;
                    };
                    if record.owner != *owner || record.state != IntentState::Terminal {
                        self.block(
                            "history",
                            Some(&owner.target),
                            "terminal_managed_proof_unavailable",
                        );
                    } else if let Some(directory) =
                        self.remote_mirrors.get(&owner.intent_id).cloned()
                    {
                        let parent = owner.parent_intent.as_ref().and_then(|id| records.get(id));
                        let valid =
                            record.outcome.as_deref() == Some("execution_returned")
                                && parent.is_some_and(|parent| {
                                    parent.owner.kind == "remote_unit"
                                        && parent.owner.instance_id == owner.instance_id
                                })
                                && directory.as_ref().is_some_and(|directory| {
                                    record.storage_roots.iter().any(|root| {
                                        root.kind == "execution" && &root.path == directory
                                    }) && remote_mirror_current(directory, owner)
                                });
                        if valid {
                            if let Some(directory) = &directory {
                                // Remote status/stream publication may continue.
                                // Its immutable ownership sidecar remains in the
                                // fingerprint set, and local runner adoption of
                                // this exact mirror is refused by RunStore.
                                self.external_mutable.insert(directory.clone());
                                self.external_mutable.insert(directory.join("run.json"));
                            }
                            if self.observation.external.len() < MAX_OUTPUT {
                                self.observation.external.push(observe::ExcludedWork {
                                    collection: "remote_mirrors",
                                    target: owner.target.clone(),
                                    reason: "verified_remote_mirror",
                                });
                            }
                        } else {
                            self.block(
                                "remote_mirrors",
                                Some(&owner.target),
                                "remote_origin_not_proven",
                            );
                        }
                    } else if let Some(directory) =
                        self.sidecar_agents.get(&owner.intent_id).cloned()
                    {
                        let binding = directory
                            .as_ref()
                            .filter(|directory| {
                                record.storage_roots.iter().any(|root| {
                                    root.kind == "execution" && &root.path == *directory
                                })
                            })
                            .ok_or(())
                            .and_then(|directory| {
                                ended_sidecar_agent_current(directory, owner, &record.storage_roots)
                            });
                        match binding {
                            Ok(Some(key)) => self.cover_metadata(key),
                            Ok(None) => (), // Different transcript filename; no metadata association inferred.
                            Err(()) => self.block(
                                "agent_executions",
                                Some(&owner.target),
                                "ended_agent_execution_not_proven",
                            ),
                        }
                    } else if let Some(directory) = self.parked.get(&owner.intent_id).cloned() {
                        let valid = directory.as_ref().is_some_and(|directory| {
                            record
                                .storage_roots
                                .iter()
                                .any(|root| root.kind == "execution" && &root.path == directory)
                                && parked_candidate_current(directory, owner)
                        });
                        if valid {
                            if self.observation.owned.len() < MAX_OUTPUT {
                                self.observation.owned.push(observe::ObservedWork {
                                    collection: "parked_workflows",
                                    target: owner.target.clone(),
                                    owner: owner.clone(),
                                });
                            }
                        } else {
                            self.block(
                                "parked_workflows",
                                Some(&owner.target),
                                "parked_execution_changed",
                            );
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                for owner in batch.iter().rev() {
                    self.proof_jobs.push_front(owner.clone());
                }
                self.retry_later = true;
            }
            _ => self.block("history", None, "terminal_managed_proof_unavailable"),
        }
        batch.len()
    }

    fn cursor_step(&mut self) -> usize {
        let mut cursor = self.cursor.take().unwrap();
        match cursor.entries.next() {
            None => {
                self.remember(&cursor.path);
            }
            Some(Err(_)) => self.block("inventory", None, "unreadable_directory"),
            Some(Ok(entry)) => {
                let bytes = entry.file_name().to_bytes();
                if bytes == b"." || bytes == b".." {
                    self.cursor = Some(cursor);
                    return 1;
                }
                if let Ok(name) = std::str::from_utf8(bytes) {
                    let path = cursor.path.join(name);
                    let job = match &cursor.kind {
                        Collection::Runs => {
                            Some(Job::Execution(path, name.into(), false, cursor.depth))
                        }
                        Collection::Agentiflows if name.starts_with("af_") => {
                            Some(Job::Execution(path, name.into(), true, cursor.depth))
                        }
                        Collection::Sessions => Some(Job::Session(path, name.into(), 0)),
                        Collection::Transcripts if name.ends_with(".meta.json") => {
                            Some(Job::Metadata(cursor.path.clone(), name.into()))
                        }
                        Collection::Queue(session)
                            if name.ends_with(".json") || name.ends_with(".processing") =>
                        {
                            Some(Job::Queue(
                                cursor.path.clone(),
                                session.clone(),
                                name.into(),
                            ))
                        }
                        Collection::Queue(_) if !name.ends_with(".cancelled") => {
                            self.block("session_queue", None, "unresolved_queue_artifact");
                            None
                        }
                        Collection::Workspaces if name.ends_with(".toml") => {
                            Some(Job::Workspace(cursor.path.clone(), name.into()))
                        }
                        Collection::Workers if name.ends_with(".serve.lock") => {
                            Some(Job::Worker(cursor.path.clone(), name.into()))
                        }
                        _ => None,
                    };
                    if let Some(job) = job {
                        self.jobs.push_back(job);
                    }
                } else {
                    self.block("inventory", None, "invalid_filename");
                }
                self.cursor = Some(cursor);
            }
        }
        1
    }
    fn run_job(&mut self, context: &Context, snapshot: &Snapshot, job: Job) -> usize {
        match job {
            Job::Collection(path, kind, depth) => {
                let key = (path.clone(), format!("{kind:?}"));
                if !self.visited.insert(key) {
                    return 1;
                }
                if !self.remember(&path) {
                    return 1;
                }
                match observe::open_absolute(&path) {
                    Ok(directory) => match rustix::fs::Dir::read_from(&directory) {
                        Ok(entries) => {
                            self.cursor = Some(Cursor {
                                _directory: directory,
                                entries,
                                path,
                                kind,
                                depth,
                            })
                        }
                        Err(_) => self.block("inventory", None, "unreadable_directory"),
                    },
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(_) => self.block("inventory", None, "unreadable_or_unsafe_root"),
                }
                2
            }
            Job::Execution(path, id, flow, depth) => {
                if !self.visited.insert((path.clone(), "execution".into())) {
                    return 1;
                }
                if depth > 32 {
                    self.block("executions", Some(&id), "descendant_depth_limit");
                    return 1;
                }
                let record = path.join(if flow { "agentiflow.json" } else { "run.json" });
                let sidecar = path.join("managed-execution.json");
                if !self.remember(&path) || !self.remember(&record) || !self.remember(&sidecar) {
                    return 3;
                }
                let leaf = observe::observe_unit(
                    &path,
                    Unit::Execution {
                        id: &id,
                        agentiflow: flow,
                    },
                    snapshot,
                );
                for owner in &leaf.sidecar_agents {
                    match self.sidecar_agents.entry(owner.intent_id.clone()) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(Some(path.clone()));
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry)
                            if entry.get().as_ref() != Some(&path) =>
                        {
                            entry.insert(None);
                        }
                        _ => (),
                    }
                }
                for owner in &leaf.remote_owners {
                    match self.remote_mirrors.entry(owner.intent_id.clone()) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(Some(path.clone()));
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry)
                            if entry.get().as_ref() != Some(&path) =>
                        {
                            entry.insert(None);
                        }
                        _ => (),
                    }
                }
                for owner in &leaf.parked_owners {
                    match self.parked.entry(owner.intent_id.clone()) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(Some(path.clone()));
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry)
                            if entry.get().as_ref() != Some(&path) =>
                        {
                            entry.insert(None);
                        }
                        _ => (),
                    }
                }
                let work = self.merge_leaf(context, leaf);
                self.remember(&record);
                self.remember(&sidecar);
                self.remember(&path);
                self.jobs.push_back(Job::Collection(
                    path.join("sub"),
                    Collection::Runs,
                    depth + 1,
                ));
                work + 7
            }
            Job::Session(path, id, offset) => {
                let record = path.join("session.json");
                if !self.remember(&path) || !self.remember(&record) {
                    return 2;
                }
                let leaf =
                    observe::observe_unit(&path, Unit::SessionPage { id: &id, offset }, snapshot);
                if let Some(offset) = leaf.next_offset {
                    self.jobs
                        .push_front(Job::Session(path.clone(), id.clone(), offset));
                }
                if offset == 0 {
                    self.jobs.push_back(Job::Collection(
                        path.join("queue"),
                        Collection::Queue(id),
                        0,
                    ));
                }
                let work = self.merge_leaf(context, leaf);
                self.remember(&record);
                work + 3
            }
            Job::Queue(path, session, file) => {
                let record = path.join(&file);
                if !self.remember(&record) {
                    return 1;
                }
                let leaf = observe::observe_unit(
                    &path,
                    Unit::Queue {
                        session: &session,
                        file: &file,
                    },
                    snapshot,
                );
                let work = self.merge_leaf(context, leaf);
                self.remember(&record);
                work + 2
            }
            Job::Metadata(path, file) => {
                let record = path.join(&file);
                if !self.remember(&record) {
                    return 1;
                }
                let leaf = observe::observe_unit(&path, Unit::Metadata { file: &file }, snapshot);
                let work = self.merge_leaf(context, leaf);
                self.remember(&record);
                work + 2
            }
            Job::Workspace(path, file) => {
                let record = path.join(&file);
                if !self.remember(&record) {
                    return 1;
                }
                let value = observe::open_absolute(&path)
                    .and_then(|dir| observe::read_file(&dir, &file))
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .and_then(|s| toml::from_str::<serde_json::Value>(&s).ok());
                if let Some(value) = value {
                    if value["id"].as_str() != file.strip_suffix(".toml") {
                        self.block("workspaces", None, "record_identity_mismatch");
                    } else if let Some(path) = value["path"].as_str() {
                        self.jobs.push_back(Job::Project(PathBuf::from(path)));
                    } else {
                        self.block("workspaces", None, "missing_workspace_root");
                    }
                } else {
                    self.block("workspaces", None, "unreadable_record");
                }
                self.remember(&record);
                4
            }
            Job::Project(path) => {
                if !self.remember(&path) || observe::open_absolute(&path).is_err() {
                    self.block("workspaces", None, "unreadable_or_unsafe_root");
                    return 2;
                }
                self.jobs.push_back(Job::Collection(
                    path.join(".rupu/transcripts"),
                    Collection::Transcripts,
                    0,
                ));
                2
            }
            Job::Worker(path, file) => {
                self.remember(&path.join(file));
                self.block("autoflow_workers", None, "producer_lease_not_reconciled");
                2
            }
        }
    }
    fn response(&self, work: usize) -> Qualification {
        let mut observation = self.observation.clone();
        if self.phase != Phase::Complete {
            observation.complete = false;
        }
        Qualification {
            schema: "rupu.managed_drain_qualification.v1",
            scope: "recorded_managed_instance",
            phase: self.phase,
            processed_items: self.processed,
            work_this_advance: work,
            pending_items: self.jobs.len()
                + self.proof_jobs.len()
                + usize::from(self.cursor.is_some()),
            validated_items: self.validated,
            receipt: self.receipt.clone(),
            revision: self.key.revision,
            requires_fenced_producer_barrier: true,
            observation,
        }
    }
}

fn ended_sidecar_agent_current(
    directory: &Path,
    owner: &OwnerStamp,
    roots: &[StorageRoot],
) -> Result<Option<observe::MetadataKey>, ()> {
    if owner.kind != "agent_run" {
        return Err(());
    }
    let dir = observe::open_absolute(directory).map_err(|_| ())?;
    if !matches!(observe::read_file(&dir, "run.json"), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        return Err(());
    }
    let sidecar: serde_json::Value = serde_json::from_slice(
        &observe::read_file(&dir, "managed-execution.json").map_err(|_| ())?,
    )
    .map_err(|_| ())?;
    if sidecar["schema"] != "rupu.managed_execution.v1"
        || serde_json::from_value::<OwnerStamp>(sidecar["owner"].clone())
            .ok()
            .as_ref()
            != Some(owner)
    {
        return Err(());
    }
    let transcript = Path::new(sidecar["transcript_path"].as_str().ok_or(())?);
    let parent = transcript.parent().ok_or(())?;
    if !transcript.is_absolute()
        || !roots
            .iter()
            .any(|root| root.kind == "transcripts" && root.path == parent)
    {
        return Err(());
    }
    let key = observe::metadata_key_at(parent, &owner.target).ok_or(())?;
    // Agentiflow rounds may use a different actual filename. That execution
    // ended, but its path cannot prove the identity of runID.meta.json.
    Ok((transcript.file_name().and_then(|name| name.to_str())
        == Some(format!("{}.jsonl", owner.target).as_str()))
    .then_some(key))
}

fn remote_mirror_current(directory: &Path, owner: &OwnerStamp) -> bool {
    if owner.kind != "remote_unit" || owner.parent_intent.is_none() {
        return false;
    }
    let Ok(dir) = observe::open_absolute(directory) else {
        return false;
    };
    let record = observe::read_file(&dir, "run.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let sidecar = observe::read_file(&dir, "managed-execution.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    record.as_ref().is_some_and(|record| {
        record["id"].as_str() == Some(owner.target.as_str())
            && observe::recorded_execution_status(record)
    }) && sidecar.is_some_and(|sidecar| {
        sidecar["schema"] == "rupu.managed_execution.v1"
            && serde_json::from_value::<OwnerStamp>(sidecar["owner"].clone())
                .ok()
                .as_ref()
                == Some(owner)
    })
}

fn parked_candidate_current(directory: &Path, owner: &OwnerStamp) -> bool {
    if owner.kind != "workflow_run" {
        return false;
    }
    if rupu_orchestrator::runs::local_runner_dirs()
        .iter()
        .any(|path| path == directory || path.canonicalize().ok().as_deref() == Some(directory))
    {
        return false;
    }
    let Ok(dir) = observe::open_absolute(directory) else {
        return false;
    };
    let record = observe::read_file(&dir, "run.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let sidecar = observe::read_file(&dir, "managed-execution.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    record
        .as_ref()
        .is_some_and(|record| observe::parked_workflow_record(record, &owner.target))
        && sidecar.is_some_and(|sidecar| {
            sidecar["schema"] == "rupu.managed_execution.v1"
                && serde_json::from_value::<OwnerStamp>(sidecar["owner"].clone())
                    .ok()
                    .as_ref()
                    == Some(owner)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rupu_runtime::managed_work::OwnerStamp;
    use serde_json::json;
    use std::{
        fs,
        io::Write,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    };

    const LAUNCH: &str = "352b0b5b-8851-4c1c-9c91-5c347bdc2f18";
    fn write(path: &Path, value: serde_json::Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }
    fn fixture_history(context: &Context, count: usize, managed: bool) {
        // Build immutable archive fixtures directly, so this acceptance test
        // measures read-side scaling rather than 5000 quadratic journal writes.
        // Foundation tests separately exercise durable archive publication.
        let archive = context.global_dir.join(".managed-work/archive");
        fs::DirBuilder::new().mode(0o700).create(&archive).unwrap();
        for index in 0..count {
            let id = format!("run_{index:05}");
            let dir = context.global_dir.join("runs").join(&id);
            write(
                &dir.join("run.json"),
                json!({"id":id,"status":"completed","finished_at":"2026-11-18T00:00:00Z"}),
            );
            if managed {
                let owner = OwnerStamp {
                    instance_id: context.instance_id.clone(),
                    generation: context.generation,
                    launch_id: context.launch_id.clone(),
                    intent_id: format!("intent_{index:05}"),
                    parent_intent: None,
                    continuation_of: None,
                    kind: "workflow_run".into(),
                    target: id,
                };
                write(
                    &dir.join("managed-execution.json"),
                    json!({"schema":"rupu.managed_execution.v1","owner":owner}),
                );
                let proof = json!({"schema":"rupu.managed_work.archive.v1","owner":owner,"pid":null,"outcome":"completed","storage_roots":[]});
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(archive.join(format!("{}.json", owner.intent_id)))
                    .unwrap();
                file.write_all(&serde_json::to_vec(&proof).unwrap())
                    .unwrap();
            }
        }
    }
    fn drive(cache: &Cache, context: &Context, snapshot: &Snapshot) -> (Qualification, usize) {
        for advances in 1..=1000 {
            let next = cache.advance(context, snapshot);
            assert!(
                next.work_this_advance <= 1000,
                "an advance exceeded its work bound: {}",
                next.work_this_advance
            );
            if matches!(
                next.phase,
                Phase::Complete | Phase::Blocked | Phase::Invalidated
            ) {
                return (next, advances);
            }
        }
        panic!("bounded fixture did not finish qualification");
    }

    #[test]
    fn five_thousand_managed_terminal_runs_finish_across_bounded_advances() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        fixture_history(&context, 5000, true);
        let mut active = Vec::new();
        for index in 0..3 {
            let guard = context
                .begin("agent_run", &format!("active_{index}"))
                .unwrap();
            active.push(guard.stamp().clone());
        }
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        assert_eq!(
            cache.advance(&context, &snapshot).phase,
            Phase::WaitingForSettlement
        );
        for owner in active {
            context.finish(&owner, "completed").unwrap();
        }
        let snapshot = context.snapshot(1000).unwrap();
        let (result, advances) = drive(&cache, &context, &snapshot);
        assert_eq!(
            result.phase,
            Phase::Complete,
            "{:?}",
            result.observation.blockers
        );
        assert!(
            advances > 20,
            "the fixture must exercise persisted multi-poll progress"
        );
        assert!(result.processed_items > 5000);
        assert!(result.validated_items > 10000);
        assert!(result.requires_fenced_producer_barrier);
        assert!(cache.receipt_is_current(&context, &snapshot, result.receipt.as_deref().unwrap()));
    }

    #[test]
    fn a_managed_revision_change_invalidates_in_progress_qualification() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        fixture_history(&context, 600, false);
        let guard = context.begin("workflow_run", "run_control").unwrap();
        let owner = guard.stamp().clone();
        drop(guard);
        context.finish(&owner, "completed").unwrap();
        let old = context.fence().unwrap();
        let cache = Cache::default();
        assert_eq!(cache.advance(&context, &old).phase, Phase::Scanning);
        context.request_cancel(&owner).unwrap();
        assert_eq!(cache.advance(&context, &old).phase, Phase::Invalidated);
        let current = context.snapshot(1000).unwrap();
        let (result, _) = drive(&cache, &context, &current);
        assert_eq!(
            result.phase,
            Phase::Complete,
            "{:?}",
            result.observation.blockers
        );
        assert!(!cache.receipt_is_current(&context, &old, result.receipt.as_deref().unwrap()));
    }

    #[test]
    fn filesystem_mutation_is_detected_during_the_revalidation_pass() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        fixture_history(&context, 300, false);
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        for _ in 0..100 {
            if cache.advance(&context, &snapshot).phase == Phase::Revalidating {
                break;
            }
        }
        let changed = {
            let held = cache.state.lock().unwrap();
            let state = held.as_ref().unwrap();
            assert_eq!(state.phase, Phase::Revalidating);
            state
                .proofs
                .iter()
                .skip(state.validated)
                .find(|(p, _)| p.file_name().is_some_and(|v| v == "run.json"))
                .unwrap()
                .0
                .clone()
        };
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&changed).unwrap()).unwrap();
        value["status"] = json!("running");
        write(&changed, value);
        let (result, _) = drive(&cache, &context, &snapshot);
        assert_eq!(result.phase, Phase::Invalidated);
        assert!(result.receipt.is_none());
    }

    #[test]
    fn nonterminal_legacy_work_remains_a_blocker_after_large_history_scan() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        fixture_history(&context, 1100, false);
        write(
            &context.global_dir.join("runs/run_unknown/run.json"),
            json!({"id":"run_unknown","status":"running"}),
        );
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        let (result, advances) = drive(&cache, &context, &snapshot);
        assert!(advances > 1);
        assert_eq!(result.phase, Phase::Blocked);
        assert!(!result.observation.complete);
        assert!(result.receipt.is_none());
        assert!(result
            .observation
            .blockers
            .iter()
            .any(|b| b.reason == "ownership_not_recorded"));
    }

    #[test]
    fn session_history_rows_are_paged_instead_of_stopping_at_one_thousand() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        let runs=(0..5000).map(|i|json!({"run_id":format!("run_{i}"),"status":"ok","completed_at":"2026-11-18T00:00:00Z"})).collect::<Vec<_>>();
        write(
            &context.global_dir.join("sessions/ses_one/session.json"),
            json!({"session_id":"ses_one","runs":runs}),
        );
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        let (result, advances) = drive(&cache, &context, &snapshot);
        assert_eq!(
            result.phase,
            Phase::Complete,
            "{:?}",
            result.observation.blockers
        );
        assert!(advances >= 20);
        assert_eq!(result.observation.scanned_entries, 5000);
    }
    fn parked_fixture(
        context: &Context,
        status: &str,
        runner: Option<u32>,
        correct_root: bool,
    ) -> OwnerStamp {
        let directory = context.global_dir.join("runs/run_parked");
        fs::create_dir_all(&directory).unwrap();
        let binding = if correct_root {
            directory.clone()
        } else {
            let other = context.global_dir.join("unrelated");
            fs::create_dir_all(&other).unwrap();
            other
        };
        let mut guard = context.begin("workflow_run", "run_parked").unwrap();
        guard.record_storage_root("execution", &binding).unwrap();
        let owner = guard.stamp().clone();
        write(
            &directory.join("managed-execution.json"),
            json!({"schema":"rupu.managed_execution.v1","owner":owner}),
        );
        write(
            &directory.join("run.json"),
            json!({"id":"run_parked","status":status,"runner_pid":runner}),
        );
        guard.terminal("execution_returned").unwrap();
        drop(guard);
        context.compact_settled().unwrap();
        owner
    }

    #[test]
    fn parked_archived_workflows_expose_exact_actions_but_still_block_stop() {
        for status in ["paused", "awaiting_approval"] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            let owner = parked_fixture(&context, status, None, true);
            let snapshot = context.fence().unwrap();
            assert!(snapshot.entries.is_empty());
            let (result, _) = drive(&Cache::default(), &context, &snapshot);
            assert_eq!(result.phase, Phase::Blocked);
            assert!(result.receipt.is_none());
            assert_eq!(
                result.observation.owned.len(),
                1,
                "{:?}",
                result.observation.blockers
            );
            assert_eq!(result.observation.owned[0].collection, "parked_workflows");
            assert_eq!(result.observation.owned[0].owner, owner);
            assert!(result
                .observation
                .blockers
                .iter()
                .any(|b| b.reason == "parked_workflow_requires_cancellation"));
        }
    }

    #[test]
    fn stale_running_or_live_parked_runner_never_becomes_a_parked_action() {
        for (status, pid) in [("running", None), ("paused", Some(std::process::id()))] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            parked_fixture(&context, status, pid, true);
            let snapshot = context.fence().unwrap();
            let (result, _) = drive(&Cache::default(), &context, &snapshot);
            assert_eq!(result.phase, Phase::Blocked);
            assert!(result.observation.owned.is_empty());
        }
    }

    #[test]
    fn parked_receipt_from_a_different_storage_root_is_not_actionable() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        parked_fixture(&context, "paused", None, false);
        let snapshot = context.fence().unwrap();
        let (result, _) = drive(&Cache::default(), &context, &snapshot);
        assert_eq!(result.phase, Phase::Blocked);
        assert!(result.observation.owned.is_empty());
        assert!(result
            .observation
            .blockers
            .iter()
            .any(|b| b.reason == "parked_execution_changed"));
    }
    fn mirror_fixture(context: &Context, parent_kind: &str, correct_root: bool) -> OwnerStamp {
        let parent = context
            .begin(parent_kind, "remote_host/requested_run")
            .unwrap();
        let parent_owner = parent.stamp().clone();
        let child_context = parent.context();
        drop(parent);
        let directory = context.global_dir.join("runs/run_actual");
        fs::create_dir_all(&directory).unwrap();
        let mut child = child_context.begin("remote_unit", "run_actual").unwrap();
        let owner = child.stamp().clone();
        let binding = if correct_root {
            directory.clone()
        } else {
            let other = context.global_dir.join("unrelated");
            fs::create_dir_all(&other).unwrap();
            other
        };
        child.record_storage_root("execution", &binding).unwrap();
        write(
            &directory.join("managed-execution.json"),
            json!({"schema":"rupu.managed_execution.v1","owner":owner}),
        );
        // A remote PID can collide with this process; it must not override
        // authoritative external connector and actual-ID mirror provenance.
        write(
            &directory.join("run.json"),
            json!({"id":"run_actual","status":"running","runner_pid":std::process::id()}),
        );
        child.terminal("execution_returned").unwrap();
        drop(child);
        if parent_kind != "remote_unit" {
            context.finish(&parent_owner, "completed").unwrap();
        }
        context.compact_settled().unwrap();
        owner
    }

    #[test]
    fn exact_remote_mirror_lineage_is_excluded_while_remote_work_continues() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        mirror_fixture(&context, "remote_unit", true);
        let snapshot = context.fence().unwrap();
        assert_eq!(snapshot.total_unresolved, 0);
        assert_eq!(snapshot.total_remote_unresolved, 1);
        let (result, _) = drive(&Cache::default(), &context, &snapshot);
        assert_eq!(
            result.phase,
            Phase::Complete,
            "{:?}",
            result.observation.blockers
        );
        assert!(result.observation.owned.is_empty());
        assert!(result
            .observation
            .external
            .iter()
            .any(|e| e.target == "run_actual" && e.reason == "verified_remote_mirror"));
        assert_eq!(
            context.snapshot(1000).unwrap().total_remote_unresolved,
            1,
            "observation never cancels remote work"
        );
    }

    #[test]
    fn generic_placement_parent_or_wrong_storage_cannot_exclude_a_mirror() {
        for (kind, correct_root) in [("placed_unit", true), ("remote_unit", false)] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            mirror_fixture(&context, kind, correct_root);
            let snapshot = context.fence().unwrap();
            let (result, _) = drive(&Cache::default(), &context, &snapshot);
            assert_eq!(result.phase, Phase::Blocked);
            assert!(!result
                .observation
                .external
                .iter()
                .any(|e| e.reason == "verified_remote_mirror"));
            assert!(result
                .observation
                .blockers
                .iter()
                .any(|b| b.reason == "remote_origin_not_proven"));
        }
    }

    #[test]
    fn remote_backend_labels_without_private_lineage_remain_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        write(
            &context.global_dir.join("runs/run_unknown/run.json"),
            json!({"id":"run_unknown","status":"running","backend_id":"ssh","worker_id":"remote_host"}),
        );
        let snapshot = context.fence().unwrap();
        let (result, _) = drive(&Cache::default(), &context, &snapshot);
        assert_eq!(result.phase, Phase::Blocked);
        assert!(result.observation.external.is_empty());
    }

    #[test]
    fn artifact_mutation_invalidation_refreshes_a_parked_action_without_epoch_change() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        parked_fixture(&context, "paused", None, true);
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        let (before, _) = drive(&cache, &context, &snapshot);
        assert_eq!(before.phase, Phase::Blocked);
        write(
            &context.global_dir.join("runs/run_parked/run.json"),
            json!({"id":"run_parked","status":"cancelled","finished_at":"2026-11-18T00:00:00Z"}),
        );
        assert_eq!(context.snapshot(1000).unwrap().revision, snapshot.revision);
        cache.invalidate();
        let (after, _) = drive(&cache, &context, &snapshot);
        assert_eq!(
            after.phase,
            Phase::Complete,
            "{:?}",
            after.observation.blockers
        );
        let receipt = after.receipt.unwrap();
        assert!(cache.receipt_is_current(&context, &snapshot, &receipt));
        cache.invalidate();
        assert!(cache.completed_receipt(&context, &snapshot).is_none());
    }
    #[test]
    fn completed_receipt_is_epoch_bound_not_a_short_time_window() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        let (result, _) = drive(&cache, &context, &snapshot);
        assert_eq!(result.phase, Phase::Complete);
        cache.state.lock().unwrap().as_mut().unwrap().completed_at =
            Some(Instant::now() - Duration::from_secs(60));
        assert!(cache.receipt_is_current(&context, &snapshot, result.receipt.as_deref().unwrap()));
        assert_eq!(cache.advance(&context, &snapshot).phase, Phase::Complete);
        cache.invalidate();
        assert!(cache.completed_receipt(&context, &snapshot).is_none());
    }
    #[test]
    fn completed_receipt_refuses_any_remaining_owned_action() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        let owner = parked_fixture(&context, "paused", None, true);
        write(
            &context.global_dir.join("runs/run_parked/run.json"),
            json!({"id":"run_parked","status":"cancelled","finished_at":"2026-11-18T00:00:00Z"}),
        );
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        let (result, _) = drive(&cache, &context, &snapshot);
        assert_eq!(result.phase, Phase::Complete);
        cache
            .state
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .observation
            .owned
            .push(observe::ObservedWork {
                collection: "parked_workflows",
                target: "run_parked".into(),
                owner,
            });
        assert!(cache.completed_receipt(&context, &snapshot).is_none());
    }
    #[test]
    fn proven_remote_status_progress_does_not_prevent_local_qualification() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        fixture_history(&context, 400, false);
        mirror_fixture(&context, "remote_unit", true);
        let snapshot = context.fence().unwrap();
        let cache = Cache::default();
        for _ in 0..100 {
            if cache.advance(&context, &snapshot).phase == Phase::Revalidating {
                break;
            }
        }
        let directory = context.global_dir.join("runs/run_actual");
        {
            let held = cache.state.lock().unwrap();
            let state = held.as_ref().unwrap();
            assert_eq!(state.phase, Phase::Revalidating);
            assert!(state.external_mutable.contains(&directory.join("run.json")));
            assert!(!state
                .external_mutable
                .contains(&directory.join("managed-execution.json")));
        }
        write(
            &directory.join("run.pending"),
            json!({"id":"run_actual","status":"running","active_step_id":"next_remote_step"}),
        );
        fs::rename(directory.join("run.pending"), directory.join("run.json")).unwrap();
        let (result, _) = drive(&cache, &context, &snapshot);
        assert_eq!(
            result.phase,
            Phase::Complete,
            "{:?}",
            result.observation.blockers
        );
        assert_eq!(context.snapshot(1000).unwrap().total_remote_unresolved, 1);
    }
    fn sidecar_agent_fixture(
        context: &Context,
        kind: &str,
        outcome: &str,
        bind: bool,
    ) -> OwnerStamp {
        let directory = context.global_dir.join("runs/run_assembled");
        let transcripts = context.global_dir.join("transcripts");
        fs::create_dir_all(&directory).unwrap();
        fs::create_dir_all(&transcripts).unwrap();
        let mut guard = context.begin(kind, "run_assembled").unwrap();
        let owner = guard.stamp().clone();
        guard
            .record_storage_root("transcripts", &transcripts)
            .unwrap();
        if bind {
            guard.record_storage_root("execution", &directory).unwrap();
        }
        write(
            &directory.join("managed-execution.json"),
            json!({"schema":"rupu.managed_execution.v1","owner":owner,"transcript_path":transcripts.join("run_assembled.jsonl")}),
        );
        write(
            &transcripts.join("run_assembled.meta.json"),
            json!({"run_id":"run_assembled"}),
        );
        guard.terminal(outcome).unwrap();
        drop(guard);
        context.compact_settled().unwrap();
        owner
    }

    #[test]
    fn ended_assembled_agent_without_business_record_covers_its_transcript_metadata() {
        for outcome in ["execution_returned", "cancelled", "failed"] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            sidecar_agent_fixture(&context, "agent_run", outcome, true);
            let snapshot = context.fence().unwrap();
            let (result, _) = drive(&Cache::default(), &context, &snapshot);
            assert_eq!(
                result.phase,
                Phase::Complete,
                "{:?}",
                result.observation.blockers
            );
            assert!(result.observation.owned.is_empty());
            assert!(!context
                .global_dir
                .join("runs/run_assembled/run.json")
                .exists());
        }
    }

    #[test]
    fn sidecar_agent_without_exact_execution_root_remains_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        sidecar_agent_fixture(&context, "agent_run", "execution_returned", false);
        let snapshot = context.fence().unwrap();
        let (result, _) = drive(&Cache::default(), &context, &snapshot);
        assert_eq!(result.phase, Phase::Blocked);
        assert!(result
            .observation
            .blockers
            .iter()
            .any(|b| b.reason == "ended_agent_execution_not_proven"));
    }

    #[test]
    fn sidecar_only_workflow_or_agentiflow_cannot_inherit_agent_completion() {
        for kind in ["workflow_run", "agentiflow_run"] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            sidecar_agent_fixture(&context, kind, "execution_returned", true);
            let snapshot = context.fence().unwrap();
            let (result, _) = drive(&Cache::default(), &context, &snapshot);
            assert_eq!(result.phase, Phase::Blocked);
            assert!(result.receipt.is_none());
        }
    }

    #[test]
    fn malformed_or_active_business_record_is_not_sidecar_only_completion() {
        for contents in [
            b"{malformed".as_slice(),
            br#"{"id":"run_assembled","status":"running"}"#.as_slice(),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            sidecar_agent_fixture(&context, "agent_run", "execution_returned", true);
            fs::write(
                context.global_dir.join("runs/run_assembled/run.json"),
                contents,
            )
            .unwrap();
            let snapshot = context.fence().unwrap();
            let (result, _) = drive(&Cache::default(), &context, &snapshot);
            assert_eq!(result.phase, Phase::Blocked);
            assert!(result.receipt.is_none());
        }
    }

    #[test]
    fn ended_agent_never_hides_unsettled_command_or_nested_workflow() {
        for child_kind in ["command_supervisor", "workflow_run"] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            let directory = context.global_dir.join("runs/run_assembled");
            fs::create_dir_all(&directory).unwrap();
            let mut agent = context.begin("agent_run", "run_assembled").unwrap();
            agent.record_storage_root("execution", &directory).unwrap();
            write(
                &directory.join("managed-execution.json"),
                json!({"schema":"rupu.managed_execution.v1","owner":agent.stamp()}),
            );
            let agent_owner = agent.stamp().clone();
            let child_context = agent.context();
            drop(agent);
            let child = child_context.begin(child_kind, "run_child").unwrap();
            let child_owner = child.stamp().clone();
            drop(child);
            context.finish(&agent_owner, "cancelled").unwrap();
            let snapshot = context.fence().unwrap();
            assert!(snapshot
                .entries
                .iter()
                .any(|entry| entry.owner == child_owner));
            let result = Cache::default().advance(&context, &snapshot);
            assert_eq!(result.phase, Phase::WaitingForSettlement);
            assert!(result.receipt.is_none());
        }
    }
    #[test]
    fn same_run_id_in_another_transcript_root_is_not_suppressed() {
        for source in ["session", "execution"] {
            let temp = tempfile::tempdir().unwrap();
            let context = Context::activate(temp.path(), LAUNCH).unwrap();
            let known = context.global_dir.join("transcripts");
            let unrelated = context.global_dir.join("other-project/transcripts");
            fs::create_dir_all(&known).unwrap();
            fs::create_dir_all(&unrelated).unwrap();
            let mut registration = context.begin("agent_process", "root_registration").unwrap();
            registration
                .record_storage_root("transcripts", &unrelated)
                .unwrap();
            registration.terminal("process_exited").unwrap();
            drop(registration);
            if source == "session" {
                write(
                    &context.global_dir.join("sessions/ses_one/session.json"),
                    json!({
                        "session_id":"ses_one", "runs":[{"run_id":"run_shared", "status":"ok",
                        "completed_at":"2026-11-18T00:00:00Z", "transcript_path":known.join("run_shared.jsonl")}]
                    }),
                );
            } else {
                write(
                    &context.global_dir.join("runs/run_shared/run.json"),
                    json!({
                        "id":"run_shared", "status":"completed", "finished_at":"2026-11-18T00:00:00Z",
                        "transcript_dir":known
                    }),
                );
            }
            write(
                &known.join("run_shared.meta.json"),
                json!({"run_id":"run_shared"}),
            );
            let snapshot = context.fence().unwrap();
            assert!(observe::observe(&context.global_dir, &snapshot).complete);
            assert_eq!(
                drive(&Cache::default(), &context, &snapshot).0.phase,
                Phase::Complete
            );
            write(
                &unrelated.join("run_shared.meta.json"),
                json!({"run_id":"run_shared"}),
            );
            let single = observe::observe(&context.global_dir, &snapshot);
            assert!(!single.complete);
            assert!(single
                .blockers
                .iter()
                .any(|b| b.reason == "ownership_not_recorded"));
            let (paged, _) = drive(&Cache::default(), &context, &snapshot);
            assert_eq!(paged.phase, Phase::Blocked);
            assert!(paged
                .observation
                .blockers
                .iter()
                .any(|b| b.reason == "ownership_not_recorded"));
        }
    }

    #[test]
    fn inherited_transcript_root_does_not_expand_exact_agent_metadata_binding() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        let other = context.global_dir.join("other-project/transcripts");
        fs::create_dir_all(&other).unwrap();
        let mut parent = context.begin("workflow_run", "run_parent").unwrap();
        parent.record_storage_root("transcripts", &other).unwrap();
        let parent_owner = parent.stamp().clone();
        let child_context = parent.context();
        drop(parent);
        sidecar_agent_fixture(&child_context, "agent_run", "execution_returned", true);
        context.finish(&parent_owner, "execution_returned").unwrap();
        write(
            &other.join("run_assembled.meta.json"),
            json!({"run_id":"run_assembled"}),
        );
        let snapshot = context.fence().unwrap();
        let (result, _) = drive(&Cache::default(), &context, &snapshot);
        assert_eq!(result.phase, Phase::Blocked);
        assert!(result
            .observation
            .blockers
            .iter()
            .any(|b| b.reason == "ownership_not_recorded"));
    }

    #[test]
    fn sidecar_without_exact_transcript_path_never_uses_inherited_root_guessing() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        let owner = sidecar_agent_fixture(&context, "agent_run", "execution_returned", true);
        write(
            &context
                .global_dir
                .join("runs/run_assembled/managed-execution.json"),
            json!({"schema":"rupu.managed_execution.v1", "owner":owner}),
        );
        let snapshot = context.fence().unwrap();
        let (result, _) = drive(&Cache::default(), &context, &snapshot);
        assert_eq!(result.phase, Phase::Blocked);
        assert!(result
            .observation
            .blockers
            .iter()
            .any(|b| b.reason == "ended_agent_execution_not_proven"));
    }
    #[test]
    fn ended_round_transcript_qualifies_execution_without_guessing_metadata_name() {
        let temp = tempfile::tempdir().unwrap();
        let context = Context::activate(temp.path(), LAUNCH).unwrap();
        let owner = sidecar_agent_fixture(&context, "agent_run", "execution_returned", true);
        let transcripts = context.global_dir.join("transcripts");
        write(
            &context
                .global_dir
                .join("runs/run_assembled/managed-execution.json"),
            json!({"schema":"rupu.managed_execution.v1", "owner":owner,
                "transcript_path":transcripts.join("lead-round-2.jsonl")}),
        );
        fs::remove_file(transcripts.join("run_assembled.meta.json")).unwrap();
        let snapshot = context.fence().unwrap();
        assert_eq!(
            drive(&Cache::default(), &context, &snapshot).0.phase,
            Phase::Complete
        );
        write(
            &transcripts.join("run_assembled.meta.json"),
            json!({"run_id":"run_assembled"}),
        );
        let (result, _) = drive(&Cache::default(), &context, &snapshot);
        assert_eq!(result.phase, Phase::Blocked);
        assert!(result
            .observation
            .blockers
            .iter()
            .any(|b| b.reason == "ownership_not_recorded"));
    }
}

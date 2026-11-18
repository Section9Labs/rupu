//! Durable ownership and admission for explicitly managed local work.
//!
//! This journal proves only records written through this protocol. Its snapshot
//! is deliberately not an assertion that all Rupu producers are covered. Legacy,
//! external, uninstrumented, and remote work needs separate inventory and must
//! prevent an application from claiming that the whole runtime has drained.
//!
//! Admission, queue publication, dequeue, and fencing share a cross-process
//! nonblocking lock. An admitted intent survives a crash or ambiguous spawn;
//! dropping a guard never fabricates completion. The private journal is bounded,
//! opened without following links, atomically replaced, and fsynced before a
//! caller may acknowledge admission. This is cooperative same-user coordination,
//! not protection against malicious code already running as that user.
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub const MANAGED_CONTEXT_ENV: &str = "RUPU_MANAGED_WORK_CONTEXT";
const SCHEMA: &str = "rupu.managed_work.v1";
const MAX_ENTRIES: usize = 32_768;
const MAX_GENERATIONS: usize = 4096;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CONTEXT_BYTES: usize = 8192;
const MAX_STORAGE_ROOTS: usize = 16;
const ARCHIVE_THRESHOLD: usize = 1024;
const ARCHIVE_BATCH: usize = 64;
#[cfg(unix)]
#[path = "managed_work_archive.rs"]
mod archive;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub global_dir: PathBuf,
    pub instance_id: String,
    pub generation: u64,
    pub launch_id: String,
    pub parent_intent: Option<String>,
}

/// Immutable, exact provenance. Absence means unknown, never local ownership.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerStamp {
    pub instance_id: String,
    pub generation: u64,
    pub launch_id: String,
    pub intent_id: String,
    pub parent_intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_of: Option<String>,
    pub kind: String,
    pub target: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentState {
    Admitted,
    Running,
    Terminal,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageRoot {
    pub kind: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentRecord {
    pub owner: OwnerStamp,
    pub state: IntentState,
    /// Actual execution process, never the supervising helper.
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_pid: Option<u32>,
    /// A bounded reason why execution cleanup could not be independently
    /// observed. A blocked receipt remains unresolved even if its target exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_blocker: Option<String>,
    pub outcome: Option<String>,
    #[serde(default)]
    pub cancel_requested: bool,
    #[serde(default)]
    pub storage_roots: Vec<StorageRoot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub schema: String,
    pub instance_id: String,
    pub generation: u64,
    pub launch_id: String,
    pub fenced: bool,
    pub revision: u64,
    /// Unresolved local or possibly-local intents from every launch generation.
    /// Only `remote_unit`, stamped by the exact resolved external connector,
    /// belongs to the separate remote projection below. Names are not proof.
    pub entries: Vec<IntentRecord>,
    pub total_unresolved: usize,
    pub terminal_count: usize,
    /// External-service work remains recorded and may continue after this local
    /// CP stops. It is never silently counted as completed or cancelled.
    pub remote_entries: Vec<IntentRecord>,
    pub total_remote_unresolved: usize,
    pub remote_complete: bool,
    pub remote_truncated: bool,
    pub storage_roots: Vec<StorageRoot>,
    pub total_storage_roots: usize,
    /// Completeness of the bounded local journal projection, not producer
    /// coverage. Remote-list truncation is reported independently.
    pub complete: bool,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Generation {
    launch_id: String,
    fenced: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema: String,
    instance_id: String,
    generation: u64,
    launch_id: String,
    fenced: bool,
    revision: u64,
    entries: BTreeMap<String, IntentRecord>,
    generations: BTreeMap<u64, Generation>,
    #[serde(default)]
    retained_storage_roots: Vec<StorageRoot>,
}

static PROCESS_CONTEXT: OnceLock<Option<Context>> = OnceLock::new();
tokio::task_local! {
    static TASK_CONTEXT: Option<Context>;
}
thread_local! {
    static THREAD_CONTEXT: RefCell<Option<Option<Context>>> = const { RefCell::new(None) };
}

/// Dedicated synchronous coordinator threads may run their own runtime. Carry
/// the captured execution context on that thread without mutating environment.
/// Spawned Tokio tasks still need explicit `scope`; task locals override this.
pub fn scope_sync<T>(context: Option<Context>, action: impl FnOnce() -> T) -> T {
    struct Restore(Option<Option<Context>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            THREAD_CONTEXT.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let previous = THREAD_CONTEXT.with(|slot| slot.replace(Some(context)));
    let _restore = Restore(previous);
    action()
}

/// Install once during managed bootstrap, before background producers start.
/// `None` explicitly suppresses any inherited managed context.
pub fn set_process_context(context: Option<Context>) -> io::Result<()> {
    if let Some(context) = &context {
        context.validate_recorded()?;
    }
    PROCESS_CONTEXT
        .set(context)
        .map_err(|_| invalid("managed process context was already initialized"))
}

/// Warm workers must scope each turn from its recorded owner, including `None`
/// for legacy/unowned turns. This never changes process-wide environment.
pub async fn scope<F: Future>(context: Option<Context>, future: F) -> F::Output {
    TASK_CONTEXT.scope(context, future).await
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn denied(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn valid_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
fn valid_launch(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
fn validate_limit(limit: usize) -> io::Result<()> {
    if !(1..=1000).contains(&limit) {
        return Err(invalid("managed snapshot limit must be between 1 and 1000"));
    }
    Ok(())
}

impl Context {
    /// Start a new launch generation under the stable private instance. Old
    /// unresolved intents are retained. Repeating the same launch is idempotent
    /// and cannot reopen its fence.
    pub fn activate(global: &Path, launch_id: &str) -> io::Result<Self> {
        if !valid_launch(launch_id) {
            return Err(invalid("managed launch ID must be a UUID"));
        }
        let root = global.canonicalize()?;
        let store = Store::open(&root, true)?;
        let lock = store.lock()?;
        let mut journal = match store.read()? {
            Some(mut journal) => {
                if journal.launch_id != launch_id {
                    journal.prune_generations();
                    if journal.generations.len() >= MAX_GENERATIONS {
                        return Err(invalid("managed generation journal is full"));
                    }
                    journal.generation = journal
                        .generation
                        .checked_add(1)
                        .ok_or_else(|| invalid("managed generation exhausted"))?;
                    journal.launch_id = launch_id.to_owned();
                    journal.fenced = false;
                    journal.generations.insert(
                        journal.generation,
                        Generation {
                            launch_id: launch_id.to_owned(),
                            fenced: false,
                        },
                    );
                    journal.prune_generations();
                    journal.bump()?;
                    store.write(&journal)?;
                }
                journal
            }
            None => {
                let journal = Journal {
                    schema: SCHEMA.to_owned(),
                    instance_id: format!("managed_{}", ulid::Ulid::new()),
                    generation: 1,
                    launch_id: launch_id.to_owned(),
                    fenced: false,
                    revision: 1,
                    entries: BTreeMap::new(),
                    retained_storage_roots: Vec::new(),
                    generations: BTreeMap::from([(
                        1,
                        Generation {
                            launch_id: launch_id.to_owned(),
                            fenced: false,
                        },
                    )]),
                };
                store.write(&journal)?;
                journal
            }
        };
        // Touch no work records while acquiring a new process identity.
        let context = Self {
            global_dir: root,
            instance_id: std::mem::take(&mut journal.instance_id),
            generation: journal.generation,
            launch_id: journal.launch_id,
            parent_intent: None,
        };
        drop(lock);
        Ok(context)
    }

    pub fn current() -> io::Result<Option<Self>> {
        if let Ok(context) = TASK_CONTEXT.try_with(Clone::clone) {
            return Ok(context);
        }
        if let Some(context) = THREAD_CONTEXT.with(|slot| slot.borrow().clone()) {
            return Ok(context);
        }
        if let Some(context) = PROCESS_CONTEXT.get() {
            return Ok(context.clone());
        }
        Self::from_environment()
    }

    pub fn from_environment() -> io::Result<Option<Self>> {
        let Some(value) = std::env::var_os(MANAGED_CONTEXT_ENV) else {
            return Ok(None);
        };
        let value = value
            .to_str()
            .ok_or_else(|| invalid("managed handoff is not UTF-8"))?;
        if value.len() > MAX_CONTEXT_BYTES {
            return Err(invalid("managed handoff exceeds size limit"));
        }
        let context: Self = serde_json::from_str(value).map_err(io::Error::other)?;
        context.validate_recorded()?;
        Ok(Some(context))
    }

    pub fn child_env(&self) -> io::Result<Vec<(OsString, OsString)>> {
        self.validate_recorded()?;
        let value = serde_json::to_string(self).map_err(io::Error::other)?;
        if value.len() > MAX_CONTEXT_BYTES {
            return Err(invalid("managed handoff exceeds size limit"));
        }
        Ok(vec![
            (MANAGED_CONTEXT_ENV.into(), value.into()),
            ("RUPU_HOME".into(), self.global_dir.clone().into_os_string()),
        ])
    }

    fn journal(&self) -> io::Result<(Store, Journal)> {
        self.validate_shape()?;
        let store = Store::open(&self.global_dir, false)?;
        let mut journal = store
            .read()?
            .ok_or_else(|| denied("managed instance is missing"))?;
        if journal.instance_id != self.instance_id {
            return Err(denied("managed instance changed"));
        }
        if let Some(parent) = &self.parent_intent {
            if !journal.entries.contains_key(parent) {
                store.hydrate_parent(&mut journal, parent)?;
            }
        }
        Ok((store, journal))
    }

    fn validate_shape(&self) -> io::Result<()> {
        if !self.global_dir.is_absolute()
            || !valid_id(&self.instance_id)
            || self.generation == 0
            || !valid_launch(&self.launch_id)
            || self.parent_intent.as_ref().is_some_and(|p| !valid_id(p))
        {
            return Err(invalid("invalid managed context"));
        }
        Ok(())
    }

    /// Atomic file reads are lock-free to allow a just-spawned child to validate
    /// its handoff while its parent still holds the admission lock. New work
    /// always takes the lock and revalidates before recording an intent.
    fn validate_recorded(&self) -> io::Result<()> {
        let (_, journal) = self.journal()?;
        if let Some(parent) = &self.parent_intent {
            let record = journal
                .entries
                .get(parent)
                .ok_or_else(|| denied("managed parent intent is missing"))?;
            if record.owner.instance_id != self.instance_id
                || record.owner.generation != self.generation
                || record.owner.launch_id != self.launch_id
            {
                return Err(denied("managed parent ownership changed"));
            }
        } else if journal.generation != self.generation || journal.launch_id != self.launch_id {
            return Err(denied("managed launch generation changed"));
        }
        Ok(())
    }

    pub fn begin(&self, kind: &str, target: &str) -> io::Result<OwnerGuard> {
        self.begin_inner(kind, target, None)
    }

    /// Resume only an exact previously stamped execution. The historical link
    /// does not become a live parent or inherit its earlier cancellation signal.
    pub fn begin_continuation(
        &self,
        existing: &OwnerStamp,
        kind: &str,
        target: &str,
    ) -> io::Result<OwnerGuard> {
        self.begin_inner(kind, target, Some(existing))
    }

    fn begin_inner(
        &self,
        kind: &str,
        target: &str,
        continuation: Option<&OwnerStamp>,
    ) -> io::Result<OwnerGuard> {
        if !valid_text(kind, 64) || !valid_text(target, 1024) {
            return Err(invalid("invalid managed producer kind or target"));
        }
        self.validate_shape()?;
        let store = Store::open(&self.global_dir, false)?;
        let lock = admission_lock(&store)?;
        let mut journal = store
            .read()?
            .ok_or_else(|| denied("managed instance is missing"))?;
        journal.ensure_open(self)?;
        if journal.needs_compaction() {
            store.compact_settled(&mut journal, ARCHIVE_BATCH)?;
        }
        if let Some(original) = continuation {
            store.hydrate_owner(&mut journal, original)?;
        }
        if journal.entries.len() >= MAX_ENTRIES {
            return Err(invalid("managed journal is full; admission refused"));
        }
        if let Some(parent) = &self.parent_intent {
            let record = journal
                .entries
                .get(parent)
                .ok_or_else(|| denied("managed parent intent is missing"))?;
            if record.owner.instance_id != self.instance_id
                || record.owner.generation != self.generation
                || record.owner.launch_id != self.launch_id
                || record.state == IntentState::Terminal
            {
                return Err(denied("managed parent cannot admit descendants"));
            }
        }
        if let Some(original) = continuation {
            journal.exact_owner(original)?;
            if original.target != target {
                return Err(denied("managed continuation target changed"));
            }
        }
        let stamp = OwnerStamp {
            instance_id: self.instance_id.clone(),
            generation: self.generation,
            launch_id: self.launch_id.clone(),
            intent_id: format!("intent_{}", ulid::Ulid::new()),
            parent_intent: self.parent_intent.clone(),
            continuation_of: continuation.map(|owner| owner.intent_id.clone()),
            kind: kind.to_owned(),
            target: target.to_owned(),
        };
        let mut storage_roots = BTreeSet::new();
        for ancestor in [
            self.parent_intent.as_deref(),
            continuation.map(|owner| owner.intent_id.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            storage_roots.extend(journal.entries[ancestor].storage_roots.iter().cloned());
        }
        if storage_roots.len() > MAX_STORAGE_ROOTS {
            return Err(invalid("managed storage root limit exceeded"));
        }
        journal.entries.insert(
            stamp.intent_id.clone(),
            IntentRecord {
                owner: stamp.clone(),
                state: IntentState::Admitted,
                pid: None,
                supervisor_pid: None,
                observation_blocker: None,
                outcome: None,
                cancel_requested: false,
                storage_roots: storage_roots.into_iter().collect(),
            },
        );
        journal.bump()?;
        store.write(&journal)?;
        Ok(OwnerGuard {
            store,
            _lock: lock,
            journal,
            stamp,
            global_dir: self.global_dir.clone(),
            dirty: false,
        })
    }

    /// Exact recorded-owner lock. Fencing blocks admission and dequeue, not
    /// cancellation or truthful terminal observations from older generations.
    pub fn lock_owner(&self, stamp: &OwnerStamp) -> io::Result<OwnerGuard> {
        if self.instance_id != stamp.instance_id {
            return Err(denied("managed owner belongs to a different instance"));
        }
        let store = Store::open(&self.global_dir, false)?;
        let lock = store.lock()?;
        let mut journal = store
            .read()?
            .ok_or_else(|| denied("managed instance is missing"))?;
        store.hydrate_owner(&mut journal, stamp)?;
        Ok(OwnerGuard {
            store,
            _lock: lock,
            journal,
            stamp: stamp.clone(),
            global_dir: self.global_dir.clone(),
            dirty: false,
        })
    }

    pub fn from_stamp(global: &Path, stamp: &OwnerStamp) -> io::Result<Self> {
        let context = Self {
            global_dir: global.canonicalize()?,
            instance_id: stamp.instance_id.clone(),
            generation: stamp.generation,
            launch_id: stamp.launch_id.clone(),
            parent_intent: Some(stamp.intent_id.clone()),
        };
        let (_, journal) = context.journal()?;
        journal.exact_owner(stamp)?;
        Ok(context)
    }

    pub fn for_owner(&self, stamp: &OwnerStamp) -> io::Result<Self> {
        if self.instance_id != stamp.instance_id {
            return Err(denied("managed instance changed"));
        }
        Self::from_stamp(&self.global_dir, stamp)
    }

    /// Exact intent represented by this execution context. A CP root has none.
    pub fn owner_stamp(&self) -> io::Result<Option<OwnerStamp>> {
        let (_, journal) = self.journal()?;
        let Some(parent) = &self.parent_intent else {
            return Ok(None);
        };
        let record = journal
            .entries
            .get(parent)
            .ok_or_else(|| denied("managed parent intent is missing"))?;
        if record.owner.generation != self.generation || record.owner.launch_id != self.launch_id {
            return Err(denied("managed parent ownership changed"));
        }
        Ok(Some(record.owner.clone()))
    }

    /// Exact bounded receipt lookup for reconciliation. A missing snapshot
    /// row is not completion evidence; the operator can read this immutable
    /// owner/outcome record even after settled rows have been archived.
    pub fn intent_record(&self, intent_id: &str) -> io::Result<IntentRecord> {
        if !valid_id(intent_id) {
            return Err(invalid("invalid managed intent ID"));
        }
        let (store, mut journal) = self.journal()?;
        if !journal.entries.contains_key(intent_id) {
            store.hydrate_parent(&mut journal, intent_id)?;
        }
        journal
            .entries
            .get(intent_id)
            .cloned()
            .ok_or_else(|| denied("managed ownership proof is missing"))
    }

    /// Batch exact receipt lookup with one active-journal read and a shared
    /// in-memory archive ancestry cache. Preserve caller order; never enumerate
    /// historical storage or turn a missing proof into a terminal result.
    pub fn intent_records(&self, intent_ids: &[String]) -> io::Result<Vec<IntentRecord>> {
        if intent_ids.len() > 256 || intent_ids.iter().any(|id| !valid_id(id)) {
            return Err(invalid(
                "managed receipt batch must contain at most 256 valid intent IDs",
            ));
        }
        if intent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let (store, mut journal) = self.journal()?;
        let initial_entries = journal.entries.len();
        let mut records = Vec::with_capacity(intent_ids.len());
        for id in intent_ids {
            if !journal.entries.contains_key(id) {
                // Each individual hydration is separately bounded at 256
                // proofs. This aggregate cap prevents a batch of unrelated
                // long histories from doing unbounded archive I/O.
                if journal.entries.len().saturating_sub(initial_entries) >= 4096 {
                    return Err(invalid(
                        "managed receipt batch ancestry exceeds bound; request a smaller batch",
                    ));
                }
                store.hydrate_parent(&mut journal, id)?;
            }
            records.push(
                journal
                    .entries
                    .get(id)
                    .cloned()
                    .ok_or_else(|| denied("managed ownership proof is missing"))?,
            );
        }
        Ok(records)
    }

    /// Resolve an unambiguous active-journal target only. Historical resumes
    /// must supply their exact recorded sidecar stamp; archive directories are
    /// never enumerated to guess an old owner from a same-name target.
    pub fn find_owner(&self, kind: &str, target: &str) -> io::Result<OwnerStamp> {
        let (_, journal) = self.journal()?;
        let mut matches = journal
            .entries
            .values()
            .filter(|record| record.owner.kind == kind && record.owner.target == target);
        let owner = matches
            .next()
            .ok_or_else(|| denied("managed target ownership is missing"))?;
        if matches.next().is_some() {
            return Err(denied("managed target ownership is ambiguous"));
        }
        Ok(owner.owner.clone())
    }

    pub fn request_cancel(&self, stamp: &OwnerStamp) -> io::Result<()> {
        self.lock_owner(stamp)?.request_cancel()
    }

    /// Lock-free bounded observation of an exact persistent cancellation signal.
    pub fn cancel_requested(&self, stamp: &OwnerStamp) -> io::Result<bool> {
        let (store, mut journal) = self.journal()?;
        store.hydrate_owner(&mut journal, stamp)?;
        let mut next = Some(stamp.intent_id.as_str());
        for _ in 0..MAX_ENTRIES {
            let Some(id) = next else {
                return Ok(false);
            };
            let record = journal
                .entries
                .get(id)
                .ok_or_else(|| invalid("managed cancellation ancestor is missing"))?;
            if record.cancel_requested {
                return Ok(true);
            }
            next = record.owner.parent_intent.as_deref();
        }
        Err(invalid("managed cancellation ancestry exceeds bound"))
    }

    /// Persist an exact observation failure without inventing termination.
    /// Retry only lease contention; never repeat command execution or cleanup.
    pub fn record_observation_blocker(&self, stamp: &OwnerStamp, reason: &str) -> io::Result<()> {
        for attempt in 0..=25 {
            match self.lock_owner(stamp) {
                Ok(mut guard) => return guard.record_observation_blocker(reason),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && attempt < 25 => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded observation loop returns on its last attempt")
    }

    /// Retry only the exact idempotent metadata finalization, never execution
    /// or provider calls. A transient admission lock cannot silently discard an
    /// observed exit. Exhaustion remains an explicit unresolved error.
    pub fn finish(&self, stamp: &OwnerStamp, outcome: &str) -> io::Result<()> {
        for attempt in 0..=25 {
            match self.lock_owner(stamp) {
                Ok(mut guard) => return guard.terminal(outcome),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && attempt < 25 => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded finalization loop returns on its last attempt")
    }

    /// Async metadata-only finalization avoids blocking a Tokio worker while
    /// another producer publishes a queue entry under the admission lock.
    pub async fn finish_observed(&self, stamp: &OwnerStamp, outcome: &str) -> io::Result<()> {
        for attempt in 0..=25 {
            match self.lock_owner(stamp) {
                Ok(mut guard) => return guard.terminal(outcome),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && attempt < 25 => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded finalization loop returns on its last attempt")
    }

    pub fn record_storage_root(
        &self,
        stamp: &OwnerStamp,
        kind: &str,
        path: &Path,
    ) -> io::Result<()> {
        self.lock_owner(stamp)?.record_storage_root(kind, path)
    }

    /// Validate ownership and ancestry once; subsequent polling reads only tiny
    /// private per-intent markers, not the whole potentially large journal.
    pub fn cancellation_watch(&self, stamp: &OwnerStamp) -> io::Result<CancellationWatch> {
        let (store, mut journal) = self.journal()?;
        store.hydrate_owner(&mut journal, stamp)?;
        let mut ancestors = Vec::new();
        let mut requested = false;
        let mut next = Some(stamp.intent_id.as_str());
        while let Some(id) = next {
            if ancestors.len() >= 256 {
                return Err(invalid("managed cancellation ancestry exceeds bound"));
            }
            let record = &journal.entries[id];
            requested |= record.cancel_requested;
            ancestors.push(id.to_owned());
            next = record.owner.parent_intent.as_deref();
        }
        Ok(CancellationWatch {
            store,
            ancestors,
            requested,
        })
    }

    /// Archive one bounded batch of provably settled leaves. This does not
    /// discard unknown outcomes or retire historical ownership evidence.
    pub fn compact_settled(&self) -> io::Result<Snapshot> {
        let store = Store::open(&self.global_dir, false)?;
        let _lock = store.lock()?;
        let mut journal = store
            .read()?
            .ok_or_else(|| denied("managed instance is missing"))?;
        journal.exact_context(self)?;
        store.compact_settled(&mut journal, ARCHIVE_BATCH)?;
        Ok(journal.snapshot(1000))
    }

    pub fn snapshot(&self, limit: usize) -> io::Result<Snapshot> {
        validate_limit(limit)?;
        let (_, journal) = self.journal()?;
        Ok(journal.snapshot(limit))
    }

    /// Execute a synchronous, exact-launch self-stop decision while the
    /// admission lease excludes a new generation. The callback must verify its
    /// separate inventory/completeness evidence; a fenced journal alone does
    /// not prove every producer drained. Never await or acquire this lease again
    /// inside the callback. This grants no authority to signal another process.
    pub fn with_fenced_revision<T>(
        &self,
        expected: u64,
        callback: impl FnOnce(&Snapshot) -> io::Result<T>,
    ) -> io::Result<T> {
        self.validate_shape()?;
        if self.parent_intent.is_some() {
            return Err(denied(
                "managed self-stop requires the root control-plane context",
            ));
        }
        let store = Store::open(&self.global_dir, false)?;
        let _lock = store.lock()?;
        let journal = store
            .read()?
            .ok_or_else(|| denied("managed instance is missing"))?;
        journal.exact_context(self)?;
        if journal.revision != expected {
            return Err(denied("managed inventory revision changed; review again"));
        }
        if !journal.fenced
            || journal
                .generations
                .values()
                .any(|generation| !generation.fenced)
        {
            return Err(denied("managed admission must be fenced before self-stop"));
        }
        callback(&journal.snapshot(1000))
    }

    pub fn fence(&self) -> io::Result<Snapshot> {
        self.fence_inner(None)
    }

    pub fn fence_if_revision(&self, expected: u64) -> io::Result<Snapshot> {
        self.fence_inner(Some(expected))
    }

    fn fence_inner(&self, expected: Option<u64>) -> io::Result<Snapshot> {
        self.validate_shape()?;
        let store = Store::open(&self.global_dir, false)?;
        let _lock = store.lock()?;
        let mut journal = store
            .read()?
            .ok_or_else(|| denied("managed instance is missing"))?;
        journal.exact_context(self)?;
        if expected.is_some_and(|revision| revision != journal.revision) {
            return Err(denied("managed inventory revision changed; review again"));
        }
        if !journal.fenced {
            journal.fenced = true;
            for generation in journal.generations.values_mut() {
                generation.fenced = true;
            }
            journal.bump()?;
            store.write(&journal)?;
        }
        Ok(journal.snapshot(1000))
    }
}

/// Holds the journal's cross-process lock through the caller's queue/spawn
/// publication. Never hold this across an `.await` that waits for a child to
/// acquire admission. An unresolved dropped guard remains visible after restart.
pub struct OwnerGuard {
    store: Store,
    _lock: StoreLock,
    journal: Journal,
    stamp: OwnerStamp,
    global_dir: PathBuf,
    // A failed atomic replacement/fsync must be retried before an idempotent
    // operation can report success from this guard's in-memory state.
    dirty: bool,
}

impl OwnerGuard {
    pub fn stamp(&self) -> &OwnerStamp {
        &self.stamp
    }
    pub fn context(&self) -> Context {
        Context {
            global_dir: self.global_dir.clone(),
            instance_id: self.stamp.instance_id.clone(),
            generation: self.stamp.generation,
            launch_id: self.stamp.launch_id.clone(),
            parent_intent: Some(self.stamp.intent_id.clone()),
        }
    }
    pub fn ensure_open(&self) -> io::Result<()> {
        self.journal.ensure_open(&self.context())
    }
    pub fn state(&self) -> IntentState {
        self.journal.entries[&self.stamp.intent_id].state
    }
    pub fn cancel_requested(&self) -> bool {
        self.journal
            .ancestor_cancel_requested(&self.stamp.intent_id)
            .unwrap_or(true)
    }
    pub fn request_cancel(&mut self) -> io::Result<()> {
        let record = self
            .journal
            .entries
            .get_mut(&self.stamp.intent_id)
            .ok_or_else(|| denied("managed intent is missing"))?;
        // A returned root may still have detached descendants. Cancellation
        // records an ancestor signal without rewriting its terminal outcome.
        if !record.cancel_requested {
            record.cancel_requested = true;
            self.persist()?;
        }
        self.flush()?;
        // Repeating after an ambiguous crash repairs a missing marker. The
        // journal is committed first and request success requires both writes.
        self.store.write_cancel(&self.stamp.intent_id)
    }
    pub fn record_storage_root(&mut self, kind: &str, path: &Path) -> io::Result<()> {
        if !valid_storage_kind(kind) {
            return Err(invalid("unsupported managed storage root kind"));
        }
        let path = path.canonicalize()?;
        #[cfg(unix)]
        let _directory = crate::retention_lease::open_directory(&path)?;
        if path.as_os_str().len() > 4096 {
            return Err(invalid("managed storage path exceeds bound"));
        }
        let root = StorageRoot {
            kind: kind.to_owned(),
            path,
        };
        let record = self
            .journal
            .entries
            .get_mut(&self.stamp.intent_id)
            .ok_or_else(|| denied("managed intent is missing"))?;
        if record.storage_roots.contains(&root) {
            return self.flush();
        }
        if record.state == IntentState::Terminal {
            return Err(denied("terminal managed storage provenance is immutable"));
        }
        if record.storage_roots.len() >= MAX_STORAGE_ROOTS {
            return Err(invalid("managed storage root limit exceeded"));
        }
        record.storage_roots.push(root);
        record.storage_roots.sort();
        self.persist()
    }
    pub fn set_running(&mut self, pid: Option<u32>) -> io::Result<()> {
        if self.stamp.kind == "command_supervisor" {
            return Err(invalid(
                "managed commands require separate target and supervisor PIDs",
            ));
        }
        self.set_running_identity(pid, None)
    }

    /// The receipt keeps target and helper distinct. These recorded PIDs are
    /// observation data, not permission to signal a process later by saved ID.
    pub fn set_running_supervised(
        &mut self,
        target_pid: u32,
        supervisor_pid: u32,
    ) -> io::Result<()> {
        if self.stamp.kind != "command_supervisor"
            || target_pid == 0
            || supervisor_pid == 0
            || target_pid == supervisor_pid
        {
            return Err(invalid("invalid managed command supervisor identity"));
        }
        self.set_running_identity(Some(target_pid), Some(supervisor_pid))
    }

    fn set_running_identity(
        &mut self,
        pid: Option<u32>,
        supervisor_pid: Option<u32>,
    ) -> io::Result<()> {
        self.ensure_open()?;
        if pid == Some(0) {
            return Err(invalid("invalid managed process PID"));
        }
        let record = self
            .journal
            .entries
            .get_mut(&self.stamp.intent_id)
            .ok_or_else(|| denied("managed intent is missing"))?;
        if record.state == IntentState::Terminal {
            return Err(denied("managed intent is terminal"));
        }
        if record.state == IntentState::Running {
            if record.pid != pid || record.supervisor_pid != supervisor_pid {
                return Err(denied("managed running process identity changed"));
            }
            return self.flush();
        }
        record.state = IntentState::Running;
        record.pid = pid;
        record.supervisor_pid = supervisor_pid;
        self.persist()
    }
    /// Store only operator-safe enumerated uncertainty. Direct target reaping
    /// does not clear this reason or prove that its anchored group is empty.
    pub fn record_observation_blocker(&mut self, reason: &str) -> io::Result<()> {
        if self.stamp.kind != "command_supervisor" || !valid_observation_blocker(reason) {
            return Err(invalid("unsupported managed observation blocker"));
        }
        let record = self
            .journal
            .entries
            .get_mut(&self.stamp.intent_id)
            .ok_or_else(|| denied("managed intent is missing"))?;
        if record.state == IntentState::Terminal {
            return Err(denied(
                "cannot replace a terminal receipt with unresolved observation",
            ));
        }
        if record.observation_blocker.as_deref() == Some(reason) {
            return self.flush();
        }
        record.observation_blocker = Some(reason.to_owned());
        self.persist()
    }

    /// Only call from an authoritative outcome, failed spawn before launch, or
    /// observed process exit. This never recursively terminalizes descendants.
    pub fn terminal(&mut self, outcome: &str) -> io::Result<()> {
        if !matches!(
            outcome,
            "completed"
                | "failed"
                | "cancelled"
                | "spawn_failed"
                | "process_exited"
                | "execution_returned"
                | "cancelled_before_execution"
        ) {
            return Err(invalid("unsupported managed terminal outcome"));
        }
        let record = self
            .journal
            .entries
            .get_mut(&self.stamp.intent_id)
            .ok_or_else(|| denied("managed intent is missing"))?;
        if record.observation_blocker.is_some() {
            return Err(denied("managed command cleanup remains unverified"));
        }
        if record.state == IntentState::Terminal {
            if record.outcome.as_deref() == Some(outcome) || outcome == "process_exited" {
                return self.flush();
            }
            return Err(denied("managed terminal outcome already recorded"));
        }
        record.state = IntentState::Terminal;
        record.outcome = Some(outcome.to_owned());
        self.persist()
    }
    fn persist(&mut self) -> io::Result<()> {
        // Set dirty before revision allocation too: exhausted revisions cannot
        // turn a second same-outcome call into an unpersisted success.
        self.dirty = true;
        self.journal.bump()?;
        self.flush()
    }
    fn flush(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self.journal.revision == u64::MAX {
            return Err(invalid("managed revision exhausted"));
        }
        self.store.write(&self.journal)?;
        self.dirty = false;
        Ok(())
    }
}

/// Retry only lock acquisition, before reading or mutating an intent. A
/// freshly exec'd child may reach admission while its spawning parent still
/// publishes its PID. Retrying the entire `begin` operation after an I/O error
/// could duplicate an ambiguously committed intent and is forbidden.
fn admission_lock(store: &Store) -> io::Result<StoreLock> {
    for attempt in 0..=25 {
        match store.lock() {
            Ok(lock) => return Ok(lock),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && attempt < 25 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("bounded admission lock loop returns on its last attempt")
}

fn valid_observation_blocker(reason: &str) -> bool {
    matches!(
        reason,
        "command_group_unsupported"
            | "command_group_permission_denied"
            | "command_group_unavailable"
            | "command_group_malformed"
            | "command_group_deadline_exceeded"
            | "command_group_anchor_lost"
            | "command_group_incomplete"
    )
}

fn valid_outcome(outcome: &str) -> bool {
    matches!(
        outcome,
        "completed"
            | "failed"
            | "cancelled"
            | "spawn_failed"
            | "process_exited"
            | "execution_returned"
            | "cancelled_before_execution"
    )
}

fn valid_storage_kind(kind: &str) -> bool {
    matches!(
        kind,
        "transcripts"
            | "runs"
            | "agentiflows"
            | "sessions"
            | "workspace"
            | "autoflow"
            | "execution"
    )
}

pub struct CancellationWatch {
    store: Store,
    ancestors: Vec<String>,
    requested: bool,
}
impl CancellationWatch {
    pub fn is_requested(&self) -> io::Result<bool> {
        if self.requested {
            return Ok(true);
        }
        for intent in &self.ancestors {
            if self.store.read_cancel(intent)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Journal {
    fn needs_compaction(&self) -> bool {
        // A conservative byte estimate also triggers maintenance before long
        // custom paths reach the serialized bound below the row threshold.
        let roots_bytes = |roots: &[StorageRoot]| {
            roots
                .iter()
                .map(|root| 128 + 2 * (root.kind.len() + root.path.as_os_str().len()))
                .sum::<usize>()
        };
        let estimated = self
            .entries
            .values()
            .map(|record| {
                1024 + 2 * (record.owner.kind.len() + record.owner.target.len())
                    + roots_bytes(&record.storage_roots)
            })
            .sum::<usize>()
            + roots_bytes(&self.retained_storage_roots);
        self.entries.len() >= ARCHIVE_THRESHOLD || estimated as u64 >= MAX_BYTES / 2
    }
    fn prune_generations(&mut self) {
        let needed: BTreeSet<_> = self
            .entries
            .values()
            .map(|record| record.owner.generation)
            .collect();
        for (generation, record) in &mut self.generations {
            if *generation != self.generation && !needed.contains(generation) {
                // Superseded CP roots cannot admit: ensure_open requires the
                // current generation whenever parent_intent is None. There is
                // also no surviving parent intent through which a descendant
                // could enter. Close this proven-empty generation before its
                // identity moves exclusively into immutable historical proofs.
                record.fenced = true;
            }
        }
        self.generations.retain(|generation, record| {
            *generation == self.generation || needed.contains(generation) || !record.fenced
        });
    }
    fn bump(&mut self) -> io::Result<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("managed revision exhausted"))?;
        Ok(())
    }
    fn exact_context(&self, context: &Context) -> io::Result<()> {
        if self.instance_id != context.instance_id
            || self.generation != context.generation
            || self.launch_id != context.launch_id
        {
            return Err(denied("managed launch generation changed"));
        }
        Ok(())
    }
    fn ensure_open(&self, context: &Context) -> io::Result<()> {
        if self.instance_id != context.instance_id {
            return Err(denied("managed instance changed"));
        }
        let generation = self
            .generations
            .get(&context.generation)
            .filter(|generation| generation.launch_id == context.launch_id)
            .ok_or_else(|| denied("managed generation is missing"))?;
        // Existing workers continue across a CP restart, but a superseded CP
        // cannot start fresh roots. Descendants retain their original fence.
        if context.parent_intent.is_none() {
            self.exact_context(context)?;
        }
        if generation.fenced {
            return Err(denied("managed runtime is draining; admission is closed"));
        }
        if let Some(parent) = &context.parent_intent {
            if self.ancestor_cancel_requested(parent)? {
                return Err(denied(
                    "managed execution is cancelling; admission is closed",
                ));
            }
        }
        Ok(())
    }
    fn ancestor_cancel_requested(&self, intent: &str) -> io::Result<bool> {
        let mut next = Some(intent);
        for _ in 0..MAX_ENTRIES {
            let Some(id) = next else {
                return Ok(false);
            };
            let record = self
                .entries
                .get(id)
                .ok_or_else(|| invalid("managed ancestor is missing"))?;
            if record.cancel_requested {
                return Ok(true);
            }
            next = record.owner.parent_intent.as_deref();
        }
        Err(invalid("managed ancestry exceeds bound"))
    }
    fn exact_owner(&self, owner: &OwnerStamp) -> io::Result<()> {
        if owner.instance_id != self.instance_id
            || self.entries.get(&owner.intent_id).map(|r| &r.owner) != Some(owner)
        {
            return Err(denied(
                "managed ownership does not match the recorded intent",
            ));
        }
        Ok(())
    }
    fn snapshot(&self, limit: usize) -> Snapshot {
        // `remote_unit` is minted only after Fleet resolves the exact connector
        // used for dispatch and that implementation attests external execution.
        // Generic dispatch and Local aliases use `placed_unit`, which remains
        // local/unknown here. Never infer exclusion from target or host names.
        let local = |record: &&IntentRecord| record.owner.kind != "remote_unit";
        let remote = |record: &&IntentRecord| record.owner.kind == "remote_unit";
        let total_unresolved = self
            .entries
            .values()
            .filter(local)
            .filter(|record| record.state != IntentState::Terminal)
            .count();
        let entries = self
            .entries
            .values()
            .filter(local)
            .filter(|record| record.state != IntentState::Terminal)
            .take(limit)
            .cloned()
            .collect();
        let total_remote_unresolved = self
            .entries
            .values()
            .filter(remote)
            .filter(|record| record.state != IntentState::Terminal)
            .count();
        let remote_entries = self
            .entries
            .values()
            .filter(remote)
            .filter(|record| record.state != IntentState::Terminal)
            .take(limit)
            .cloned()
            .collect();
        let terminal_count = self
            .entries
            .values()
            .filter(local)
            .filter(|record| record.state == IntentState::Terminal)
            .count();
        let roots = self
            .entries
            .values()
            .flat_map(|record| record.storage_roots.iter().cloned())
            .chain(self.retained_storage_roots.iter().cloned());
        #[cfg(unix)]
        let roots = archive::consolidated_roots(roots);
        #[cfg(not(unix))]
        let roots: BTreeSet<_> = roots.collect();
        let total_storage_roots = roots.len();
        Snapshot {
            schema: SCHEMA.to_owned(),
            instance_id: self.instance_id.clone(),
            generation: self.generation,
            launch_id: self.launch_id.clone(),
            fenced: self.fenced,
            revision: self.revision,
            entries,
            total_unresolved,
            terminal_count,
            remote_entries,
            total_remote_unresolved,
            remote_complete: total_remote_unresolved <= limit,
            remote_truncated: total_remote_unresolved > limit,
            storage_roots: roots.into_iter().take(1000).collect(),
            total_storage_roots,
            complete: total_unresolved <= limit && total_storage_roots <= 1000,
            truncated: total_unresolved > limit || total_storage_roots > 1000,
        }
    }
    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA
            || !valid_id(&self.instance_id)
            || self.generation == 0
            || !valid_launch(&self.launch_id)
            || self.entries.len() > MAX_ENTRIES
            || self.revision == 0
            || self.generations.is_empty()
            || self.generations.len() > MAX_GENERATIONS
        {
            return Err(invalid("invalid managed journal"));
        }
        if self.retained_storage_roots.iter().any(|root| {
            !valid_storage_kind(&root.kind)
                || !root.path.is_absolute()
                || root.path.as_os_str().len() > 4096
        }) {
            return Err(invalid("invalid retained managed storage root"));
        }
        let current = self
            .generations
            .get(&self.generation)
            .ok_or_else(|| invalid("managed current generation is missing"))?;
        if current.launch_id != self.launch_id || current.fenced != self.fenced {
            return Err(invalid("managed current generation is inconsistent"));
        }
        for (generation, record) in &self.generations {
            if *generation == 0 || *generation > self.generation || !valid_launch(&record.launch_id)
            {
                return Err(invalid("invalid managed generation"));
            }
        }
        for (id, record) in &self.entries {
            let owner = &record.owner;
            if id != &owner.intent_id
                || !valid_id(id)
                || owner.instance_id != self.instance_id
                || owner.generation == 0
                || owner.generation > self.generation
                || !valid_launch(&owner.launch_id)
                || !valid_text(&owner.kind, 64)
                || !valid_text(&owner.target, 1024)
                || record.pid == Some(0)
                || record.supervisor_pid.is_some_and(|pid| {
                    pid == 0
                        || Some(pid) == record.pid
                        || record.pid.is_none()
                        || owner.kind != "command_supervisor"
                        || record.state == IntentState::Admitted
                })
                || record.observation_blocker.as_deref().is_some_and(|reason| {
                    !valid_observation_blocker(reason)
                        || owner.kind != "command_supervisor"
                        || record.state == IntentState::Terminal
                })
                || (record.state == IntentState::Terminal) != record.outcome.is_some()
                || record.outcome.as_deref().is_some_and(|o| {
                    !matches!(
                        o,
                        "completed"
                            | "failed"
                            | "cancelled"
                            | "spawn_failed"
                            | "process_exited"
                            | "execution_returned"
                            | "cancelled_before_execution"
                    )
                })
            {
                return Err(invalid("invalid managed intent"));
            }
            if record.storage_roots.len() > MAX_STORAGE_ROOTS
                || record.storage_roots.iter().any(|root| {
                    !valid_storage_kind(&root.kind)
                        || !root.path.is_absolute()
                        || root.path.as_os_str().len() > 4096
                })
            {
                return Err(invalid("invalid managed storage root"));
            }
            let generation = self
                .generations
                .get(&owner.generation)
                .ok_or_else(|| invalid("managed intent generation is missing"))?;
            if generation.launch_id != owner.launch_id {
                return Err(invalid("managed intent launch is inconsistent"));
            }
            if let Some(original) = &owner.continuation_of {
                let prior = self
                    .entries
                    .get(original)
                    .ok_or_else(|| invalid("managed continuation is missing"))?;
                if original == id || prior.owner.target != owner.target {
                    return Err(invalid("managed continuation target is inconsistent"));
                }
            }
            if let Some(parent) = &owner.parent_intent {
                let prior = self
                    .entries
                    .get(parent)
                    .ok_or_else(|| invalid("managed parent is missing"))?;
                if parent == id
                    || prior.owner.generation != owner.generation
                    || prior.owner.launch_id != owner.launch_id
                {
                    return Err(invalid("managed parent ownership is inconsistent"));
                }
            }
        }
        // Validate both execution ancestry and historical continuation links.
        // An iterative DFS bounds stack memory even for a corrupt long chain.
        let mut checked = BTreeSet::new();
        let mut visiting = BTreeSet::new();
        for id in self.entries.keys() {
            let mut pending = vec![(id.as_str(), false)];
            while let Some((id, exit)) = pending.pop() {
                if checked.contains(id) {
                    continue;
                }
                if exit {
                    visiting.remove(id);
                    checked.insert(id);
                    continue;
                }
                if !visiting.insert(id) {
                    return Err(invalid("managed ownership ancestry cycle"));
                }
                pending.push((id, true));
                let owner = &self.entries[id].owner;
                for reference in [
                    owner.parent_intent.as_deref(),
                    owner.continuation_of.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !checked.contains(reference) {
                        pending.push((reference, false));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
use private_store::{Store, StoreLock};
#[cfg(unix)]
mod private_store {
    use super::*;
    use rustix::fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags};
    use std::{
        fs::File,
        io::{Read, Write},
        os::unix::fs::MetadataExt,
    };
    const DIRECTORY: &str = ".managed-work";
    const LOCK: &str = "admission.lock";
    const DATA: &str = "journal.json";
    pub(super) const READ: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NONBLOCK);
    pub(super) struct Store {
        pub(super) directory: File,
    }
    pub(super) struct StoreLock(File);
    impl Drop for StoreLock {
        fn drop(&mut self) {
            let _ = fs::flock(&self.0, FlockOperation::Unlock);
        }
    }
    pub(super) fn private(file: &File, directory: bool) -> io::Result<()> {
        let metadata = file.metadata()?;
        if metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
            || if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file() || metadata.nlink() != 1
            }
        {
            return Err(denied(
                "managed journal storage must be private and owned by the current user",
            ));
        }
        Ok(())
    }
    impl Store {
        pub(super) fn open(global: &Path, create: bool) -> io::Result<Self> {
            let root = crate::retention_lease::open_directory(global)?;
            if create {
                match fs::mkdirat(&root, DIRECTORY, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
                    Ok(()) => root.sync_all()?,
                    Err(error) if error == rustix::io::Errno::EXIST => (),
                    Err(error) => return Err(error.into()),
                }
            }
            let directory = File::from(fs::openat(
                &root,
                DIRECTORY,
                READ | OFlags::DIRECTORY,
                Mode::empty(),
            )?);
            private(&directory, true)?;
            // A previous mkdir may be visible after its parent fsync failed.
            // Managed activation must re-establish that publication barrier.
            if create {
                root.sync_all()?;
            }
            Ok(Self { directory })
        }
        pub(super) fn lock(&self) -> io::Result<StoreLock> {
            let file = File::from(fs::openat(
                &self.directory,
                LOCK,
                OFlags::RDWR
                    | OFlags::CREATE
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC
                    | OFlags::NONBLOCK,
                Mode::RUSR | Mode::WUSR,
            )?);
            private(&file, false)?;
            if file.metadata()?.len() != 0 {
                return Err(invalid("managed lock must be empty"));
            }
            fs::flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "another managed admission operation is in progress",
                    )
                } else {
                    e.into()
                }
            })?;
            let named = fs::statat(&self.directory, LOCK, AtFlags::SYMLINK_NOFOLLOW)?;
            let held = fs::fstat(&file)?;
            if named.st_dev != held.st_dev
                || named.st_ino != held.st_ino
                || FileType::from_raw_mode(named.st_mode) != FileType::RegularFile
                || named.st_nlink != 1
            {
                return Err(denied("managed lock changed during acquisition"));
            }
            Ok(StoreLock(file))
        }
        pub(super) fn read(&self) -> io::Result<Option<Journal>> {
            let mut file = match fs::openat(&self.directory, DATA, READ, Mode::empty()) {
                Ok(fd) => File::from(fd),
                Err(e) if e == rustix::io::Errno::NOENT => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            private(&file, false)?;
            if file.metadata()?.len() > MAX_BYTES {
                return Err(invalid("managed journal exceeds size limit"));
            }
            let mut bytes = Vec::new();
            (&mut file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_BYTES {
                return Err(invalid("managed journal exceeds size limit"));
            }
            let journal: Journal = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
            journal.validate()?;
            Ok(Some(journal))
        }
        pub(super) fn read_cancel(&self, intent: &str) -> io::Result<bool> {
            if !valid_id(intent) {
                return Err(invalid("invalid managed cancellation intent"));
            }
            let name = format!("cancel-{intent}");
            let mut file = match fs::openat(&self.directory, name.as_str(), READ, Mode::empty()) {
                Ok(fd) => File::from(fd),
                Err(error) if error == rustix::io::Errno::NOENT => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            private(&file, false)?;
            if file.metadata()?.len() != 7 {
                return Err(invalid("invalid managed cancellation marker"));
            }
            let mut bytes = Vec::new();
            (&mut file).take(8).read_to_end(&mut bytes)?;
            if bytes != b"cancel\n" {
                return Err(invalid("invalid managed cancellation marker"));
            }
            Ok(true)
        }
        pub(super) fn write_cancel(&self, intent: &str) -> io::Result<()> {
            if !valid_id(intent) {
                return Err(invalid("invalid managed cancellation intent"));
            }
            if self.read_cancel(intent)? {
                // A prior atomic rename may be visible after its directory
                // sync failed. Repeat durability before acknowledging a retry.
                let name = format!("cancel-{intent}");
                let file = File::from(fs::openat(
                    &self.directory,
                    name.as_str(),
                    READ,
                    Mode::empty(),
                )?);
                private(&file, false)?;
                file.sync_all()?;
                self.directory.sync_all()?;
                return Ok(());
            }
            let name = format!("cancel-{intent}");
            let temporary = format!("cancel-{}.tmp", ulid::Ulid::new());
            let mut file = File::from(fs::openat(
                &self.directory,
                temporary.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?);
            let result = (|| {
                file.write_all(b"cancel\n")?;
                file.sync_all()?;
                fs::renameat(
                    &self.directory,
                    temporary.as_str(),
                    &self.directory,
                    name.as_str(),
                )?;
                self.directory.sync_all()
            })();
            if result.is_err() {
                let _ = fs::unlinkat(&self.directory, temporary.as_str(), AtFlags::empty());
            }
            result
        }
        pub(super) fn write(&self, journal: &Journal) -> io::Result<()> {
            journal.validate()?;
            let data = serde_json::to_vec(journal).map_err(io::Error::other)?;
            if data.len() as u64 > MAX_BYTES {
                return Err(invalid("managed journal exceeds size limit"));
            }
            let temp = format!("journal-{}.tmp", ulid::Ulid::new());
            let mut file = File::from(fs::openat(
                &self.directory,
                temp.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?);
            let result = (|| {
                file.write_all(&data)?;
                file.sync_all()?;
                fs::renameat(&self.directory, temp.as_str(), &self.directory, DATA)?;
                self.directory.sync_all()
            })();
            if result.is_err() {
                let _ = fs::unlinkat(&self.directory, temp.as_str(), AtFlags::empty());
            }
            result
        }
    }
}

#[cfg(not(unix))]
struct Store;
#[cfg(not(unix))]
struct StoreLock;
#[cfg(not(unix))]
impl Store {
    fn open(_: &Path, _: bool) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn lock(&self) -> io::Result<StoreLock> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn read(&self) -> io::Result<Option<Journal>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn hydrate_owner(&self, _: &mut Journal, _: &OwnerStamp) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn hydrate_parent(&self, _: &mut Journal, _: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn compact_settled(&self, _: &mut Journal, _: usize) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn read_cancel(&self, _: &str) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn write_cancel(&self, _: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
    fn write(&self, _: &Journal) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed work admission requires Unix",
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    const FIRST: &str = "352b0b5b-8851-4c1c-9c91-5c347bdc2f18";
    const SECOND: &str = "352b0b5b-8851-4c1c-9c91-5c347bdc2f19";
    fn setup() -> (tempfile::TempDir, Context) {
        let dir = tempfile::tempdir().unwrap();
        let context = Context::activate(dir.path(), FIRST).unwrap();
        (dir, context)
    }
    #[test]
    fn admission_and_fence_are_exclusive_and_drop_preserves_ambiguity() {
        let (_dir, context) = setup();
        let guard = context.begin("session_turn", "run_one").unwrap();
        assert_eq!(
            context.fence().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(context.begin("agent", "run_two").is_err());
        drop(guard);
        let snapshot = context.fence().unwrap();
        assert!(snapshot.fenced && snapshot.complete);
        assert_eq!(snapshot.total_unresolved, 1);
        assert_eq!(snapshot.entries[0].state, IntentState::Admitted);
        assert!(context.begin("agent", "run_three").is_err());
    }
    #[test]
    fn repeated_launch_cannot_reopen_and_new_launch_preserves_old_work() {
        let (dir, context) = setup();
        let guard = context.begin("session_turn", "run_one").unwrap();
        let owner = guard.stamp().clone();
        drop(guard);
        context.fence().unwrap();
        let same = Context::activate(dir.path(), FIRST).unwrap();
        assert!(same.snapshot(10).unwrap().fenced);
        let next = Context::activate(dir.path(), SECOND).unwrap();
        assert_eq!(next.instance_id, context.instance_id);
        assert_eq!(next.generation, context.generation + 1);
        assert_eq!(next.snapshot(10).unwrap().total_unresolved, 1);
        assert!(context.begin("agent", "stale").is_err());
        next.finish(&owner, "cancelled").unwrap();
        assert_eq!(next.snapshot(10).unwrap().total_unresolved, 0);
    }
    #[test]
    fn exact_ownership_prevents_adoption_and_terminal_parent_spawns() {
        let (_dir, context) = setup();
        let parent = context.begin("session_turn", "run_one").unwrap();
        let owner = parent.stamp().clone();
        let child_context = parent.context();
        drop(parent);
        let mut forged = owner.clone();
        forged.target = "run_other".into();
        assert!(context.finish(&forged, "completed").is_err());
        let child = child_context.begin("agent", "run_child").unwrap();
        let child_owner = child.stamp().clone();
        drop(child);
        context.finish(&owner, "completed").unwrap();
        assert!(child_context.begin("agent", "late_child").is_err());
        assert_eq!(context.snapshot(10).unwrap().entries[0].owner, child_owner);
    }
    #[test]
    fn stale_review_cannot_fence_new_work_and_snapshot_is_bounded() {
        let (_dir, context) = setup();
        let revision = context.snapshot(10).unwrap().revision;
        drop(context.begin("agent", "one").unwrap());
        drop(context.begin("agent", "two").unwrap());
        assert!(context.fence_if_revision(revision).is_err());
        let limited = context.snapshot(1).unwrap();
        assert!(!limited.complete && limited.truncated);
        assert_eq!(limited.entries.len(), 1);
        assert_eq!(limited.total_unresolved, 2);
        assert!(context.snapshot(0).is_err());
        assert!(context.snapshot(1001).is_err());
    }
    #[test]
    fn cancellation_after_fence_does_not_reopen_dequeue() {
        let (_dir, context) = setup();
        let owner = context
            .begin("session_turn", "queued")
            .unwrap()
            .stamp()
            .clone();
        context.fence().unwrap();
        let mut guard = context.lock_owner(&owner).unwrap();
        assert!(guard.ensure_open().is_err());
        assert!(guard.set_running(Some(1)).is_err());
        guard.terminal("cancelled").unwrap();
        assert!(guard.terminal("completed").is_err());
        assert!(guard.terminal("invented").is_err());
    }
    #[test]
    fn private_storage_rejects_symlinks_and_hardlinks_without_touching_target() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join(".managed-work")).unwrap();
        assert!(Context::activate(dir.path(), FIRST).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        let (dir, context) = setup();
        let data = dir.path().join(".managed-work/journal.json");
        std::fs::hard_link(&data, dir.path().join("copy")).unwrap();
        assert!(context.snapshot(10).is_err());
    }
    #[test]
    fn restart_keeps_owned_descendants_open_until_current_launch_fences_all() {
        let (dir, first) = setup();
        let admitted = first.begin("workflow_process", "workflow_one").unwrap();
        let owned = admitted.context();
        drop(admitted);
        let next = Context::activate(dir.path(), SECOND).unwrap();
        assert!(first.begin("agent", "stale_cp_root").is_err());
        drop(owned.begin("agent", "surviving_child").unwrap());
        next.fence().unwrap();
        assert!(owned.begin("agent", "late_child").is_err());
    }

    #[test]
    fn exact_continuation_retains_provenance_without_reopening_original() {
        let (dir, first) = setup();
        let admitted = first.begin("workflow_process", "workflow_one").unwrap();
        let original = admitted.stamp().clone();
        drop(admitted);
        first.finish(&original, "process_exited").unwrap();
        first.fence().unwrap();
        let next = Context::activate(dir.path(), SECOND).unwrap();
        assert!(next
            .begin_continuation(&original, "workflow_control", "wrong_target")
            .is_err());
        let resumed = next
            .begin_continuation(&original, "workflow_control", "workflow_one")
            .unwrap();
        assert_eq!(
            resumed.stamp().continuation_of.as_deref(),
            Some(original.intent_id.as_str())
        );
        assert_eq!(resumed.stamp().generation, next.generation);
        assert_eq!(resumed.stamp().parent_intent, None);
    }

    #[test]
    fn cheap_cancellation_watch_observes_ancestor_and_blocks_new_descendants() {
        let (_dir, context) = setup();
        let root = context.begin("workflow_process", "workflow_one").unwrap();
        let root_owner = root.stamp().clone();
        let child_context = root.context();
        drop(root);
        let child = child_context.begin("agent", "agent_one").unwrap();
        let child_owner = child.stamp().clone();
        drop(child);
        let watch = context.cancellation_watch(&child_owner).unwrap();
        assert!(!watch.is_requested().unwrap());
        context.request_cancel(&root_owner).unwrap();
        assert!(watch.is_requested().unwrap());
        assert!(context.cancel_requested(&child_owner).unwrap());
        assert!(child_context.begin("agent", "late_child").is_err());
        assert!(context.lock_owner(&child_owner).unwrap().cancel_requested());
        context.request_cancel(&root_owner).unwrap();
    }

    #[test]
    fn terminal_ancestor_cancellation_reaches_live_descendants() {
        let (_dir, context) = setup();
        let root = context.begin("workflow_process", "workflow_one").unwrap();
        let owner = root.stamp().clone();
        let child_context = root.context();
        drop(root);
        let child = child_context
            .begin("agent", "detached_child")
            .unwrap()
            .stamp()
            .clone();
        let watch = context.cancellation_watch(&child).unwrap();
        context.finish(&owner, "execution_returned").unwrap();
        assert!(!watch.is_requested().unwrap());
        context.request_cancel(&owner).unwrap();
        context.request_cancel(&owner).unwrap();
        assert!(watch.is_requested().unwrap());
        let guard = context.lock_owner(&owner).unwrap();
        assert_eq!(guard.state(), IntentState::Terminal);
        assert_eq!(
            guard.journal.entries[&owner.intent_id].outcome.as_deref(),
            Some("execution_returned")
        );
    }

    #[test]
    fn cancel_marker_corruption_is_an_error_not_not_requested() {
        use std::os::unix::fs::symlink;
        let (dir, context) = setup();
        let owner = context.begin("agent", "one").unwrap().stamp().clone();
        let watch = context.cancellation_watch(&owner).unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"cancel\n").unwrap();
        symlink(
            &outside,
            dir.path()
                .join(".managed-work")
                .join(format!("cancel-{}", owner.intent_id)),
        )
        .unwrap();
        assert!(watch.is_requested().is_err());
        assert!(context.request_cancel(&owner).is_err());
    }

    #[test]
    fn storage_roots_survive_terminalization_and_are_inherited() {
        let (dir, context) = setup();
        let root_path = dir.path().canonicalize().unwrap();
        let mut parent = context.begin("workflow_process", "workflow_one").unwrap();
        parent.record_storage_root("workspace", &root_path).unwrap();
        let owner = parent.stamp().clone();
        let child_context = parent.context();
        drop(parent);
        let child_owner = child_context.begin("agent", "one").unwrap().stamp().clone();
        context.finish(&owner, "completed").unwrap();
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(
            snapshot.storage_roots,
            vec![StorageRoot {
                kind: "workspace".into(),
                path: root_path
            }]
        );
        assert_eq!(snapshot.entries[0].owner, child_owner);
        assert_eq!(snapshot.entries[0].storage_roots, snapshot.storage_roots);
    }

    #[test]
    fn observed_finish_retries_transient_lock_and_preserves_richer_outcome() {
        let (_dir, context) = setup();
        let owner = context.begin("agent", "one").unwrap().stamp().clone();
        let guard = context.lock_owner(&owner).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(35));
            drop(guard);
        });
        context.finish(&owner, "completed").unwrap();
        release.join().unwrap();
        context.finish(&owner, "process_exited").unwrap();
        assert_eq!(context.snapshot(10).unwrap().terminal_count, 1);
    }

    #[test]
    fn child_admission_waits_for_parent_publication_without_duplicate_intents() {
        let (_dir, context) = setup();
        let parent = context.begin("workflow_process", "workflow_one").unwrap();
        let child_context = parent.context();
        let child = std::thread::spawn(move || {
            child_context
                .begin("agent", "child_one")
                .unwrap()
                .stamp()
                .clone()
        });
        std::thread::sleep(std::time::Duration::from_millis(35));
        drop(parent);
        let child_owner = child.join().unwrap();
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(snapshot.total_unresolved, 2);
        assert_eq!(
            snapshot
                .entries
                .iter()
                .filter(|entry| entry.owner == child_owner)
                .count(),
            1
        );
    }

    #[test]
    fn failed_terminal_publication_is_not_acknowledged_by_same_guard_retry() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, context) = setup();
        let owner = context.begin("agent", "one").unwrap().stamp().clone();
        let mut guard = context.lock_owner(&owner).unwrap();
        let data = dir.path().join(".managed-work/journal.json");
        let prior = std::fs::read(&data).unwrap();
        std::fs::remove_file(&data).unwrap();
        std::fs::create_dir(&data).unwrap();
        // Atomic rename cannot replace a directory. The second call must not
        // mistake the guard's in-memory terminal state for durable success.
        assert!(guard.terminal("completed").is_err());
        assert!(guard.terminal("completed").is_err());
        std::fs::remove_dir(&data).unwrap();
        std::fs::write(&data, prior).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o600)).unwrap();
        guard.terminal("completed").unwrap();
        drop(guard);
        assert_eq!(context.snapshot(10).unwrap().terminal_count, 1);
    }

    #[test]
    fn fenced_revision_self_stop_keeps_generation_activation_outside_callback() {
        let (dir, context) = setup();
        let revision = context.snapshot(10).unwrap().revision;
        assert!(context.with_fenced_revision(revision, |_| Ok(())).is_err());
        let fenced = context.fence().unwrap();
        assert!(context.with_fenced_revision(revision, |_| Ok(())).is_err());
        context
            .with_fenced_revision(fenced.revision, |snapshot| {
                assert!(snapshot.fenced);
                assert_eq!(
                    Context::activate(dir.path(), SECOND).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                Ok(())
            })
            .unwrap();
        Context::activate(dir.path(), SECOND).unwrap();
        assert!(context
            .with_fenced_revision(fenced.revision, |_| Ok(()))
            .is_err());
    }

    #[test]
    fn supervisor_receipt_preserves_distinct_exact_process_identities() {
        let (_dir, context) = setup();
        let mut guard = context.begin("command_supervisor", "command_one").unwrap();
        assert!(guard.set_running(Some(100)).is_err());
        assert!(guard.set_running_supervised(0, 101).is_err());
        assert!(guard.set_running_supervised(100, 100).is_err());
        guard.set_running_supervised(100, 101).unwrap();
        guard.set_running_supervised(100, 101).unwrap();
        assert!(guard.set_running_supervised(102, 101).is_err());
        assert!(guard.set_running_supervised(100, 103).is_err());
        let owner = guard.stamp().clone();
        drop(guard);
        let receipt = context.intent_record(&owner.intent_id).unwrap();
        assert_eq!(receipt.pid, Some(100));
        assert_eq!(receipt.supervisor_pid, Some(101));
        let mut ordinary = context.begin("agent", "ordinary").unwrap();
        assert!(ordinary.set_running_supervised(100, 101).is_err());
    }

    #[test]
    fn receipt_batches_preserve_order_and_refuse_missing_or_unbounded_inputs() {
        let (_dir, context) = setup();
        let first = context.begin("agent", "first").unwrap().stamp().clone();
        let second = context.begin("agent", "second").unwrap().stamp().clone();
        let records = context
            .intent_records(&[
                second.intent_id.clone(),
                first.intent_id.clone(),
                second.intent_id.clone(),
            ])
            .unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| record.owner.intent_id.as_str())
                .collect::<Vec<_>>(),
            [
                second.intent_id.as_str(),
                first.intent_id.as_str(),
                second.intent_id.as_str()
            ]
        );
        assert!(context
            .intent_records(&vec![first.intent_id.clone(); 257])
            .is_err());
        assert!(context.intent_records(&["../escape".into()]).is_err());
        assert!(context.intent_records(&["missing_proof".into()]).is_err());
        assert!(context.intent_records(&[]).unwrap().is_empty());
    }

    #[test]
    fn local_snapshot_keeps_ambiguous_placement_and_reports_remote_work_separately() {
        let (_dir, context) = setup();
        let remote = context
            .begin("remote_unit", "external/run_one")
            .unwrap()
            .stamp()
            .clone();
        let alias = context
            .begin("placed_unit", "alias_named_remote/run_two")
            .unwrap()
            .stamp()
            .clone();
        let local = context.begin("agent", "local").unwrap().stamp().clone();
        let limited = context.snapshot(1).unwrap();
        assert_eq!(limited.total_unresolved, 2);
        assert!(!limited.complete);
        assert_eq!(limited.total_remote_unresolved, 1);
        assert_eq!(limited.remote_entries[0].owner, remote);
        context.finish(&alias, "completed").unwrap();
        context.finish(&local, "completed").unwrap();
        let snapshot = context.snapshot(1).unwrap();
        assert!(snapshot.complete);
        assert_eq!(snapshot.total_unresolved, 0);
        assert_eq!(snapshot.terminal_count, 2);
        assert_eq!(snapshot.total_remote_unresolved, 1);
        assert_eq!(
            context.intent_record(&remote.intent_id).unwrap().state,
            IntentState::Admitted
        );
        let fenced = context.fence().unwrap();
        context
            .with_fenced_revision(fenced.revision, |scope| {
                assert_eq!(scope.total_unresolved, 0);
                assert_eq!(scope.total_remote_unresolved, 1);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn remote_truncation_does_not_hide_a_local_descendant_or_invalidate_local_scope() {
        let (_dir, context) = setup();
        let remote = context.begin("remote_unit", "external/one").unwrap();
        let child_context = remote.context();
        drop(remote);
        drop(context.begin("remote_unit", "external/two").unwrap());
        let snapshot = context.snapshot(1).unwrap();
        assert!(snapshot.complete);
        assert!(!snapshot.remote_complete && snapshot.remote_truncated);
        assert_eq!(snapshot.total_remote_unresolved, 2);
        // Even a descendant of a remote receipt is local unless its own exact
        // kind proves remote dispatch. Ancestry never broadens the exclusion.
        let child = child_context
            .begin("agent", "local_child")
            .unwrap()
            .stamp()
            .clone();
        let snapshot = context.snapshot(1).unwrap();
        assert_eq!(snapshot.total_unresolved, 1);
        assert_eq!(snapshot.entries[0].owner, child);
    }

    #[test]
    fn uncertain_command_group_remains_unresolved_after_target_exit() {
        let (_dir, context) = setup();
        let mut guard = context.begin("command_supervisor", "one").unwrap();
        guard.set_running_supervised(100, 101).unwrap();
        let owner = guard.stamp().clone();
        guard
            .record_observation_blocker("command_group_anchor_lost")
            .unwrap();
        guard
            .record_observation_blocker("command_group_anchor_lost")
            .unwrap();
        assert!(guard.terminal("process_exited").is_err());
        assert!(guard.terminal("completed").is_err());
        assert!(guard
            .record_observation_blocker("raw error with secrets")
            .is_err());
        drop(guard);
        let receipt = context.intent_record(&owner.intent_id).unwrap();
        assert_eq!(
            receipt.observation_blocker.as_deref(),
            Some("command_group_anchor_lost")
        );
        assert_eq!(receipt.state, IntentState::Running);
        assert_eq!(receipt.outcome, None);
        context.compact_settled().unwrap();
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
        let ordinary = context.begin("agent", "ordinary").unwrap().stamp().clone();
        assert!(context
            .record_observation_blocker(&ordinary, "command_group_unsupported")
            .is_err());
    }

    #[test]
    fn synchronous_context_is_restored_on_unwind() {
        let (_dir, context) = setup();
        scope_sync(Some(context.clone()), || {
            assert_eq!(Context::current().unwrap(), Some(context.clone()));
            let failure = std::panic::catch_unwind(|| {
                scope_sync(None, || {
                    assert_eq!(Context::current().unwrap(), None);
                    panic!("test unwind");
                })
            });
            assert!(failure.is_err());
            assert_eq!(Context::current().unwrap(), Some(context));
        });
    }

    #[tokio::test]
    async fn turn_scope_suppresses_inherited_process_identity() {
        let (_dir, context) = setup();
        scope(Some(context.clone()), async {
            assert_eq!(Context::current().unwrap(), Some(context));
            scope(None, async {
                assert_eq!(Context::current().unwrap(), None);
            })
            .await;
            assert!(Context::current().unwrap().is_some());
        })
        .await;
    }
}

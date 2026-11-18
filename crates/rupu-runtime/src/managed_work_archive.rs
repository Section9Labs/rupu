//! Immutable terminal proofs, addressed directly by exact intent ID.
//!
//! The active journal is bounded; archival disk usage is cumulative. There is
//! deliberately no age-based deletion: retiring a proof would make any later
//! continuation requiring it fail closed. A proof is fsynced before its active
//! row can be removed. Crash duplicates must agree exactly on immutable data.
use super::*;
use rustix::fs::{self, AtFlags, Mode, OFlags};
use std::{
    fs::File,
    io::{Read, Write},
};

const ARCHIVE_DIR: &str = "archive";
const ARCHIVE_SCHEMA: &str = "rupu.managed_work.archive.v1";
const MAX_PROOF_BYTES: u64 = 128 * 1024;
const MAX_PROOF_ANCESTRY: usize = 256;

#[cfg(test)]
thread_local! {
    static FAIL_ARCHIVE_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_ARCHIVE_PARENT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
fn sync_archive_parent(directory: &File) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_ARCHIVE_PARENT_SYNC.with(|failure| failure.replace(false)) {
        return Err(io::Error::other("injected archive parent sync failure"));
    }
    directory.sync_all()
}
fn sync_archive_directory(directory: &File) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_ARCHIVE_DIRECTORY_SYNC.with(|failure| failure.replace(false)) {
        return Err(io::Error::other("injected archive directory sync failure"));
    }
    directory.sync_all()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    schema: String,
    owner: OwnerStamp,
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supervisor_pid: Option<u32>,
    outcome: String,
    storage_roots: Vec<StorageRoot>,
}
impl Proof {
    fn from_record(record: &IntentRecord) -> io::Result<Self> {
        if record.state != IntentState::Terminal || record.observation_blocker.is_some() {
            return Err(invalid("only terminal managed intents may be archived"));
        }
        let proof = Self {
            schema: ARCHIVE_SCHEMA.into(),
            owner: record.owner.clone(),
            pid: record.pid,
            supervisor_pid: record.supervisor_pid,
            outcome: record
                .outcome
                .clone()
                .ok_or_else(|| invalid("terminal managed outcome is missing"))?,
            storage_roots: record.storage_roots.clone(),
        };
        proof.validate(&record.owner.intent_id)?;
        Ok(proof)
    }
    fn validate(&self, intent: &str) -> io::Result<()> {
        let owner = &self.owner;
        if self.schema != ARCHIVE_SCHEMA
            || owner.intent_id != intent
            || !valid_id(intent)
            || !valid_id(&owner.instance_id)
            || owner.generation == 0
            || !valid_launch(&owner.launch_id)
            || !valid_text(&owner.kind, 64)
            || !valid_text(&owner.target, 1024)
            || self.pid == Some(0)
            || self.supervisor_pid.is_some_and(|pid| {
                pid == 0
                    || Some(pid) == self.pid
                    || self.pid.is_none()
                    || owner.kind != "command_supervisor"
            })
            || owner
                .parent_intent
                .as_ref()
                .is_some_and(|id| !valid_id(id) || id == intent)
            || owner
                .continuation_of
                .as_ref()
                .is_some_and(|id| !valid_id(id) || id == intent)
            || !valid_outcome(&self.outcome)
            || self.storage_roots.len() > MAX_STORAGE_ROOTS
            || self.storage_roots.iter().any(|root| {
                !valid_storage_kind(&root.kind)
                    || !root.path.is_absolute()
                    || root.path.as_os_str().len() > 4096
            })
        {
            return Err(invalid("invalid managed archive proof"));
        }
        Ok(())
    }
    fn record(self, requested: bool) -> IntentRecord {
        IntentRecord {
            owner: self.owner,
            state: IntentState::Terminal,
            pid: self.pid,
            supervisor_pid: self.supervisor_pid,
            observation_blocker: None,
            outcome: Some(self.outcome),
            cancel_requested: requested,
            storage_roots: self.storage_roots,
        }
    }
}

impl Store {
    fn archive_directory(&self, create: bool) -> io::Result<Option<File>> {
        if create {
            match fs::mkdirat(
                &self.directory,
                ARCHIVE_DIR,
                Mode::RUSR | Mode::WUSR | Mode::XUSR,
            ) {
                Ok(()) => (),
                Err(error) if error == rustix::io::Errno::EXIST => (),
                Err(error) => return Err(error.into()),
            }
        }
        let fd = match fs::openat(
            &self.directory,
            ARCHIVE_DIR,
            private_store::READ | OFlags::DIRECTORY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(error) if error == rustix::io::Errno::NOENT && !create => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let directory = File::from(fd);
        private_store::private(&directory, true)?;
        if create {
            sync_archive_parent(&self.directory)?;
        }
        Ok(Some(directory))
    }

    fn read_proof(&self, intent: &str) -> io::Result<Option<Proof>> {
        if !valid_id(intent) {
            return Err(invalid("invalid managed archive ID"));
        }
        let Some(directory) = self.archive_directory(false)? else {
            return Ok(None);
        };
        let name = format!("{intent}.json");
        let fd = match fs::openat(
            &directory,
            name.as_str(),
            private_store::READ,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut file = File::from(fd);
        private_store::private(&file, false)?;
        if file.metadata()?.len() > MAX_PROOF_BYTES {
            return Err(invalid("managed archive proof exceeds bound"));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_PROOF_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_PROOF_BYTES {
            return Err(invalid("managed archive proof exceeds bound"));
        }
        let proof: Proof = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        proof.validate(intent)?;
        Ok(Some(proof))
    }

    fn archive_record(&self, record: &IntentRecord) -> io::Result<()> {
        let proof = Proof::from_record(record)?;
        // The immutable proof omits this mutable signal; preserve every
        // recorded request in its durable marker before removing the row.
        if record.cancel_requested {
            self.write_cancel(&record.owner.intent_id)?;
        }
        if let Some(existing) = self.read_proof(&record.owner.intent_id)? {
            if existing != proof {
                return Err(invalid(
                    "managed archive conflicts with active ownership proof",
                ));
            }
            // An earlier rename may have succeeded while its directory fsync
            // failed. Equality proves identity, not durable publication. Retry
            // the durability barrier before allowing active-row removal.
            let directory = self
                .archive_directory(false)?
                .ok_or_else(|| invalid("managed archive directory is missing"))?;
            let name = format!("{}.json", record.owner.intent_id);
            let file = File::from(fs::openat(
                &directory,
                name.as_str(),
                private_store::READ,
                Mode::empty(),
            )?);
            private_store::private(&file, false)?;
            file.sync_all()?;
            sync_archive_directory(&directory)?;
            sync_archive_parent(&self.directory)?;
            return Ok(());
        }
        let directory = self
            .archive_directory(true)?
            .ok_or_else(|| invalid("managed archive directory is missing"))?;
        let name = format!("{}.json", record.owner.intent_id);
        let temporary = format!("{}.tmp", ulid::Ulid::new());
        let bytes = serde_json::to_vec(&proof).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_PROOF_BYTES {
            return Err(invalid("managed archive proof exceeds bound"));
        }
        let mut file = File::from(fs::openat(
            &directory,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            // Writers hold the cross-process admission lock. The destination was
            // verified absent above; this operation never replaces a known proof.
            fs::renameat(&directory, temporary.as_str(), &directory, name.as_str())?;
            sync_archive_directory(&directory)?;
            sync_archive_parent(&self.directory)
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&directory, temporary.as_str(), AtFlags::empty());
        }
        result
    }

    pub(super) fn hydrate_parent(&self, journal: &mut Journal, id: &str) -> io::Result<()> {
        let proof = self.read_proof(id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "managed ownership proof is missing",
            )
        })?;
        self.hydrate_owner(journal, &proof.owner)
    }

    /// Import only the exact bounded proof ancestry needed for an old owner.
    /// Imported historical generations are closed, never resurrected admission.
    pub(super) fn hydrate_owner(
        &self,
        journal: &mut Journal,
        expected: &OwnerStamp,
    ) -> io::Result<()> {
        if expected.instance_id != journal.instance_id {
            return Err(denied("managed instance changed"));
        }
        let mut imported = BTreeMap::new();
        self.hydrate_one(
            journal,
            &expected.intent_id,
            &mut imported,
            &mut BTreeSet::new(),
        )?;
        if journal.entries.len() + imported.len() > MAX_ENTRIES {
            return Err(invalid("managed active proof ancestry exceeds capacity"));
        }
        for record in imported.values() {
            match journal.generations.get(&record.owner.generation) {
                Some(generation) if generation.launch_id != record.owner.launch_id => {
                    return Err(invalid(
                        "managed archived generation conflicts with current evidence",
                    ));
                }
                Some(_) => (),
                None => {
                    if journal.generations.len() >= MAX_GENERATIONS {
                        return Err(invalid("managed generation capacity exceeded"));
                    }
                    journal.generations.insert(
                        record.owner.generation,
                        Generation {
                            launch_id: record.owner.launch_id.clone(),
                            fenced: true,
                        },
                    );
                }
            }
        }
        journal.entries.extend(imported);
        journal.exact_owner(expected)?;
        journal.validate()
    }

    fn hydrate_one(
        &self,
        journal: &Journal,
        id: &str,
        imported: &mut BTreeMap<String, IntentRecord>,
        visiting: &mut BTreeSet<String>,
    ) -> io::Result<()> {
        if journal.entries.contains_key(id) || imported.contains_key(id) {
            return Ok(());
        }
        if visiting.len() + imported.len() >= MAX_PROOF_ANCESTRY {
            return Err(invalid("managed archive ancestry exceeds bound"));
        }
        if !visiting.insert(id.to_owned()) {
            return Err(invalid("managed archive ancestry cycle"));
        }
        let proof = self
            .read_proof(id)?
            .ok_or_else(|| denied("managed ownership proof is missing"))?;
        if proof.owner.instance_id != journal.instance_id
            || proof.owner.generation > journal.generation
        {
            return Err(denied(
                "managed archive belongs to a different instance or future generation",
            ));
        }
        for reference in [
            proof.owner.parent_intent.as_deref(),
            proof.owner.continuation_of.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            self.hydrate_one(journal, reference, imported, visiting)?;
        }
        let requested = self.read_cancel(id)?;
        imported.insert(id.to_owned(), proof.record(requested));
        visiting.remove(id);
        Ok(())
    }

    /// Bounded maintenance under the existing admission lock. Every unresolved
    /// intent keeps its entire parent/continuation closure in the active journal.
    pub(super) fn compact_settled(&self, journal: &mut Journal, limit: usize) -> io::Result<usize> {
        let mut retained = BTreeSet::new();
        let mut pending: Vec<_> = journal
            .entries
            .values()
            .filter(|record| record.state != IntentState::Terminal)
            .map(|record| record.owner.intent_id.clone())
            .collect();
        while let Some(id) = pending.pop() {
            if !retained.insert(id.clone()) {
                continue;
            }
            let record = journal
                .entries
                .get(&id)
                .ok_or_else(|| invalid("managed active ancestry is missing"))?;
            pending.extend(
                [
                    record.owner.parent_intent.clone(),
                    record.owner.continuation_of.clone(),
                ]
                .into_iter()
                .flatten(),
            );
        }
        // Remove terminal leaves first. This bounds each pass without leaving
        // a terminal row outside the batch pointing at a removed active parent.
        let referenced: BTreeSet<_> = journal
            .entries
            .values()
            .flat_map(|record| {
                [
                    record.owner.parent_intent.as_deref(),
                    record.owner.continuation_of.as_deref(),
                ]
            })
            .flatten()
            .collect();
        let removed: Vec<_> = journal
            .entries
            .values()
            .filter(|record| {
                record.state == IntentState::Terminal
                    && !retained.contains(&record.owner.intent_id)
                    && !referenced.contains(record.owner.intent_id.as_str())
            })
            .take(limit)
            .cloned()
            .collect();
        if removed.is_empty() {
            return Ok(0);
        }
        for record in &removed {
            self.archive_record(record)?;
        }
        let mut roots = journal.retained_storage_roots.clone();
        for record in &removed {
            roots.extend(record.storage_roots.iter().cloned());
        }
        journal.retained_storage_roots = consolidated_roots(roots);
        for record in &removed {
            journal.entries.remove(&record.owner.intent_id);
        }
        // Surviving rows reference only surviving rows. Historical contexts are
        // recovered by exact immutable proof, which never reopens their fence.
        journal.prune_generations();
        journal.bump()?;
        self.write(journal)?;
        Ok(removed.len())
    }
}

/// Only explicitly recorded typed collection roots provide coverage. A generic
/// workspace ancestor is not evidence that an observer traverses a custom path.
pub(super) fn consolidated_roots(roots: impl IntoIterator<Item = StorageRoot>) -> Vec<StorageRoot> {
    let roots: BTreeSet<_> = roots.into_iter().collect();
    let collections: Vec<_> = roots
        .iter()
        .filter(|root| matches!(root.kind.as_str(), "runs" | "agentiflows"))
        .collect();
    roots
        .iter()
        .filter(|root| {
            root.kind != "execution"
                || !collections
                    .iter()
                    .any(|collection| execution_is_covered(root, collection))
        })
        .cloned()
        .collect()
}

fn execution_is_covered(execution: &StorageRoot, collection: &StorageRoot) -> bool {
    let Ok(relative) = execution.path.strip_prefix(&collection.path) else {
        return false;
    };
    let parts: Vec<_> = relative.components().collect();
    // The observer visits a direct execution and /sub/<run> descendants through
    // depth 32. It does not recursively traverse arbitrary descendants, session
    // directories, or generic workspace paths.
    if parts.is_empty() || parts.len() % 2 == 0 || parts.len() > 65 {
        return false;
    }
    let component = |index: usize| match parts[index] {
        std::path::Component::Normal(name) => name.to_str(),
        _ => None,
    };
    let Some(first) = component(0) else {
        return false;
    };
    let prefix = if collection.kind == "agentiflows" {
        "af_"
    } else {
        "run_"
    };
    if !first.starts_with(prefix) || first.len() <= prefix.len() || !valid_id(first) {
        return false;
    }
    for index in (1..parts.len()).step_by(2) {
        if component(index) != Some("sub") {
            return false;
        }
        let Some(run) = component(index + 1) else {
            return false;
        };
        if !run.starts_with("run_") || run.len() <= 4 || !valid_id(run) {
            return false;
        }
    }
    true
}

#[cfg(test)]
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
    fn settled_proof_survives_compaction_restart_and_exact_continuation() {
        let (dir, context) = setup();
        let guard = context.begin("workflow_process", "workflow_one").unwrap();
        let owner = guard.stamp().clone();
        drop(guard);
        context.finish(&owner, "execution_returned").unwrap();
        context.compact_settled().unwrap();
        assert_eq!(context.snapshot(10).unwrap().terminal_count, 0);
        assert_eq!(
            Context::from_stamp(dir.path(), &owner)
                .unwrap()
                .owner_stamp()
                .unwrap(),
            Some(owner.clone())
        );
        let next = Context::activate(dir.path(), SECOND).unwrap();
        let resumed = next
            .begin_continuation(&owner, "workflow_control", "workflow_one")
            .unwrap();
        assert_eq!(
            resumed.stamp().continuation_of.as_deref(),
            Some(owner.intent_id.as_str())
        );
        drop(resumed);
        assert!(Context::from_stamp(dir.path(), &owner)
            .unwrap()
            .begin("agent", "old_generation_child")
            .is_err());
    }

    #[test]
    fn unresolved_intents_keep_parent_and_continuation_proofs_active() {
        let (_dir, context) = setup();
        let root = context.begin("workflow_process", "one").unwrap();
        let root_owner = root.stamp().clone();
        let child_context = root.context();
        drop(root);
        let child_owner = child_context
            .begin("agent", "child")
            .unwrap()
            .stamp()
            .clone();
        context.finish(&root_owner, "execution_returned").unwrap();
        context.compact_settled().unwrap();
        let (_, journal) = context.journal().unwrap();
        assert!(journal.entries.contains_key(&root_owner.intent_id));
        assert!(journal.entries.contains_key(&child_owner.intent_id));
        assert_eq!(
            journal.entries[&child_owner.intent_id].state,
            IntentState::Admitted
        );
    }

    #[test]
    fn durable_duplicate_proof_is_idempotent_but_divergence_is_refused() {
        let (_dir, context) = setup();
        let owner = context.begin("agent", "one").unwrap().stamp().clone();
        context.finish(&owner, "completed").unwrap();
        let (store, journal) = context.journal().unwrap();
        let _lock = store.lock().unwrap();
        store
            .archive_record(&journal.entries[&owner.intent_id])
            .unwrap();
        store
            .archive_record(&journal.entries[&owner.intent_id])
            .unwrap();
        let mut different = journal.entries[&owner.intent_id].clone();
        different.owner.target = "different".into();
        assert!(store.archive_record(&different).is_err());
        drop(_lock);
        context.compact_settled().unwrap();
        assert_eq!(
            Context::from_stamp(&context.global_dir, &owner)
                .unwrap()
                .owner_stamp()
                .unwrap(),
            Some(owner)
        );
    }

    #[test]
    fn existing_archive_directory_retries_failed_parent_publication() {
        let (_dir, context) = setup();
        let owner = context.begin("agent", "one").unwrap().stamp().clone();
        context.finish(&owner, "completed").unwrap();
        FAIL_ARCHIVE_PARENT_SYNC.with(|failure| failure.set(true));
        assert!(context.compact_settled().is_err());
        assert!(context.global_dir.join(".managed-work/archive").is_dir());
        FAIL_ARCHIVE_PARENT_SYNC.with(|failure| failure.set(true));
        assert!(context.compact_settled().is_err());
        assert!(context
            .journal()
            .unwrap()
            .1
            .entries
            .contains_key(&owner.intent_id));
        context.compact_settled().unwrap();
        assert_eq!(
            context.intent_record(&owner.intent_id).unwrap().owner,
            owner
        );
    }

    #[test]
    fn retry_of_equal_proof_repeats_durability_barrier_before_removing_row() {
        let (_dir, context) = setup();
        let owner = context.begin("agent", "one").unwrap().stamp().clone();
        context.finish(&owner, "completed").unwrap();
        FAIL_ARCHIVE_DIRECTORY_SYNC.with(|failure| failure.set(true));
        assert!(context.compact_settled().is_err());
        let (store, journal) = context.journal().unwrap();
        assert!(journal.entries.contains_key(&owner.intent_id));
        assert!(store.read_proof(&owner.intent_id).unwrap().is_some());
        // The existing-equal path must repeat the barrier, rather than return
        // success merely because the renamed proof is visible to this process.
        FAIL_ARCHIVE_DIRECTORY_SYNC.with(|failure| failure.set(true));
        assert!(context.compact_settled().is_err());
        assert!(context
            .journal()
            .unwrap()
            .1
            .entries
            .contains_key(&owner.intent_id));
        context.compact_settled().unwrap();
        assert!(!context
            .journal()
            .unwrap()
            .1
            .entries
            .contains_key(&owner.intent_id));
        assert_eq!(
            context.intent_record(&owner.intent_id).unwrap().owner,
            owner
        );
    }

    #[test]
    fn archived_terminal_ancestor_still_accepts_exact_cancellation() {
        let (_dir, context) = setup();
        let owner = context.begin("agent", "one").unwrap().stamp().clone();
        context.finish(&owner, "execution_returned").unwrap();
        context.compact_settled().unwrap();
        context.request_cancel(&owner).unwrap();
        assert!(context
            .cancellation_watch(&owner)
            .unwrap()
            .is_requested()
            .unwrap());
        context.compact_settled().unwrap();
        assert!(context
            .cancellation_watch(&owner)
            .unwrap()
            .is_requested()
            .unwrap());
    }

    #[test]
    fn supervisor_identity_is_retained_in_immutable_receipts() {
        let (_dir, context) = setup();
        let mut guard = context.begin("command_supervisor", "one").unwrap();
        guard.set_running_supervised(100, 101).unwrap();
        let owner = guard.stamp().clone();
        guard.terminal("process_exited").unwrap();
        drop(guard);
        context.compact_settled().unwrap();
        let receipt = context.intent_record(&owner.intent_id).unwrap();
        assert_eq!(receipt.pid, Some(100));
        assert_eq!(receipt.supervisor_pid, Some(101));
    }

    #[test]
    fn receipt_batches_mix_active_and_archived_exact_owners() {
        let (_dir, context) = setup();
        let archived = context.begin("agent", "archived").unwrap().stamp().clone();
        context.finish(&archived, "completed").unwrap();
        context.compact_settled().unwrap();
        let active = context.begin("agent", "active").unwrap().stamp().clone();
        let receipts = context
            .intent_records(&[archived.intent_id.clone(), active.intent_id.clone()])
            .unwrap();
        assert_eq!(receipts[0].owner, archived);
        assert_eq!(receipts[0].state, IntentState::Terminal);
        assert_eq!(receipts[1].owner, active);
        assert_eq!(receipts[1].state, IntentState::Admitted);
    }

    #[test]
    fn missing_or_corrupt_archive_cannot_authorize_continuation() {
        let (dir, context) = setup();
        let owner = context
            .begin("workflow_process", "one")
            .unwrap()
            .stamp()
            .clone();
        context.finish(&owner, "execution_returned").unwrap();
        context.compact_settled().unwrap();
        let path = dir
            .path()
            .join(".managed-work/archive")
            .join(format!("{}.json", owner.intent_id));
        std::fs::write(&path, b"truncated").unwrap();
        assert!(context
            .begin_continuation(&owner, "workflow_control", "one")
            .is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(Context::from_stamp(dir.path(), &owner).is_err());
    }

    #[test]
    fn typed_collection_roots_cover_execution_paths_without_workspace_guessing() {
        let roots = consolidated_roots([
            StorageRoot {
                kind: "runs".into(),
                path: "/configured/runs".into(),
            },
            StorageRoot {
                kind: "execution".into(),
                path: "/configured/runs/run_one".into(),
            },
            StorageRoot {
                kind: "workspace".into(),
                path: "/custom".into(),
            },
            StorageRoot {
                kind: "execution".into(),
                path: "/custom/executions/run_two".into(),
            },
            StorageRoot {
                kind: "execution".into(),
                path: "/configured/runs-other/run_three".into(),
            },
        ]);
        assert_eq!(roots.len(), 4);
        assert!(!roots
            .iter()
            .any(|root| root.path == Path::new("/configured/runs/run_one")));
        assert!(roots
            .iter()
            .any(|root| root.path == Path::new("/custom/executions/run_two")));
        assert!(roots
            .iter()
            .any(|root| root.path == Path::new("/configured/runs-other/run_three")));
    }

    #[test]
    fn collection_coverage_matches_observer_structure_instead_of_path_prefix() {
        let collection = StorageRoot {
            kind: "runs".into(),
            path: "/configured/runs".into(),
        };
        let covered = StorageRoot {
            kind: "execution".into(),
            path: "/configured/runs/run_one/sub/run_two".into(),
        };
        let arbitrary = StorageRoot {
            kind: "execution".into(),
            path: "/configured/runs/run_one/custom/run_two".into(),
        };
        let session = StorageRoot {
            kind: "sessions".into(),
            path: "/configured/runs".into(),
        };
        assert!(execution_is_covered(&covered, &collection));
        assert!(!execution_is_covered(&arbitrary, &collection));
        assert_eq!(consolidated_roots([session, covered.clone()]).len(), 2);
        assert_eq!(
            consolidated_roots([collection, covered, arbitrary]).len(),
            2
        );
    }

    #[test]
    fn settled_generation_capacity_is_not_a_cumulative_restart_limit() {
        let (_dir, context) = setup();
        let (store, mut journal) = context.journal().unwrap();
        let lock = store.lock().unwrap();
        journal.generation = MAX_GENERATIONS as u64;
        journal.generations = (1..=MAX_GENERATIONS as u64)
            .map(|generation| {
                (
                    generation,
                    Generation {
                        launch_id: FIRST.into(),
                        fenced: generation != MAX_GENERATIONS as u64,
                    },
                )
            })
            .collect();
        store.write(&journal).unwrap();
        drop(lock);
        let next = Context::activate(&context.global_dir, SECOND).unwrap();
        assert_eq!(next.generation, MAX_GENERATIONS as u64 + 1);
        let (_, journal) = next.journal().unwrap();
        assert_eq!(journal.generations.len(), 1);
        assert!(!journal.fenced);
    }

    #[test]
    fn cumulative_settled_work_can_pass_the_old_32768_record_ceiling() {
        let (_dir, context) = setup();
        let (store, mut journal) = context.journal().unwrap();
        let lock = store.lock().unwrap();
        for index in 0..MAX_ENTRIES {
            let owner = OwnerStamp {
                instance_id: context.instance_id.clone(),
                generation: context.generation,
                launch_id: context.launch_id.clone(),
                intent_id: format!("settled_{index:05}"),
                parent_intent: None,
                continuation_of: None,
                kind: "agent".into(),
                target: format!("run_{index}"),
            };
            journal.entries.insert(
                owner.intent_id.clone(),
                IntentRecord {
                    owner,
                    state: IntentState::Terminal,
                    pid: None,
                    supervisor_pid: None,
                    observation_blocker: None,
                    outcome: Some("completed".into()),
                    cancel_requested: false,
                    storage_roots: Vec::new(),
                },
            );
        }
        store.write(&journal).unwrap();
        drop(lock);
        // A fresh intent passes the former cumulative ceiling. Archived exact
        // ownership remains available while only active rows consume capacity.
        let guard = context.begin("agent", "new_work").unwrap();
        assert_eq!(guard.state(), IntentState::Admitted);
        drop(guard);
        let (_, journal) = context.journal().unwrap();
        assert!(journal.entries.len() < MAX_ENTRIES);
        assert_eq!(
            journal
                .entries
                .values()
                .filter(|entry| entry.state == IntentState::Admitted)
                .count(),
            1
        );
    }
}

//! Ownership recorded at execution entry, independently of a launching process.
//! A missing sidecar is legacy/unknown. An explicit `None` records an unowned
//! entry, so a later external resume cannot borrow an earlier managed stamp.
use crate::managed_work::OwnerStamp;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

pub const FILE_NAME: &str = "managed-execution.json";
/// Zero-length file held with an exclusive flock during execution.
pub const LEASE_FILE_NAME: &str = "managed.execution.lock";
const SCHEMA: &str = "rupu.managed_execution.v1";
const MAX_BYTES: u64 = 8192;

/// A foreground execution's own durable intent. Dropping an entry never
/// claims it finished: aborted futures and process crashes remain unresolved.
pub struct Entry {
    pub context: crate::managed_work::Context,
    pub owner: OwnerStamp,
    _lease: ExecutionLease,
}

/// One actual execution publisher per logical run, including unowned entries.
pub struct ExecutionLease {
    _file: std::fs::File,
}

impl ExecutionLease {
    #[cfg(unix)]
    pub fn claim(collection: &Path, target: &str) -> io::Result<Self> {
        use rustix::fs::{flock, statat, AtFlags, FlockOperation, Mode, OFlags};
        use std::{fs::File, os::unix::fs::MetadataExt};
        if target.is_empty()
            || target.len() > 256
            || !target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid execution lease target",
            ));
        }
        // Resolve the configured collection alias once. No run or lock can be
        // a symlink, even when the configured root itself uses e.g. /var.
        std::fs::create_dir_all(collection)?;
        let collection = collection.canonicalize()?;
        let directory = collection.join(target);
        ensure_directory(&collection, &directory)?;
        let root = crate::retention_lease::open_directory(&directory)?;
        let file = File::from(crate::retention_lease::open_or_create_at(
            &root,
            LEASE_FILE_NAME,
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid managed execution lease",
            ));
        }
        flock(&file, FlockOperation::NonBlockingLockExclusive)?;
        let named = statat(&root, LEASE_FILE_NAME, AtFlags::SYMLINK_NOFOLLOW)?;
        if named.st_dev as u64 != meta.dev() || named.st_ino as u64 != meta.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "managed execution lease changed",
            ));
        }
        Ok(Self { _file: file })
    }
    #[cfg(not(unix))]
    pub fn claim(_: &Path, _: &str) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "execution leases require Unix",
        ))
    }
}

impl Drop for ExecutionLease {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = rustix::fs::flock(&self._file, rustix::fs::FlockOperation::Unlock);
    }
}

impl Entry {
    /// Admit an actual run, rather than attributing it from a process ID. A
    /// managed resume must already carry a verified stamp for this exact run.
    pub fn begin(kind: &str, target: &str, dir: &Path, resuming: bool) -> io::Result<Option<Self>> {
        if target.is_empty()
            || target.len() > 256
            || !target
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid managed execution target",
            ));
        }
        let Some(context) = crate::managed_work::Context::current()? else {
            // A caller has not claimed the run yet. In particular, a duplicate
            // unowned invocation must not erase an incumbent's managed owner
            // before the run store rejects it. Publication belongs after the
            // caller's exclusive execution claim, immediately before work.
            return Ok(None);
        };
        let collection = dir.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "execution collection missing")
        })?;
        if dir.file_name().and_then(|name| name.to_str()) != Some(target) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "execution path does not match target",
            ));
        }
        let previous = if resuming {
            let previous = read_owner(dir)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "managed resume refuses unowned execution",
                )
            })?;
            if previous.kind != kind
                || previous.target != target
                || previous.instance_id != context.instance_id
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "managed resume execution ownership changed",
                ));
            }
            drop(context.lock_owner(&previous)?);
            Some(previous)
        } else {
            None
        };
        // Hold the generation admission lock across directory creation, claim,
        // and publication. A fenced new attempt cannot leave an unexplained
        // run directory, and a concurrent fence observes the admitted intent.
        let mut guard = match &previous {
            Some(previous) => context.begin_continuation(previous, kind, target)?,
            None => context.begin(kind, target)?,
        };
        let owner = guard.stamp().clone();
        let child = guard.context();
        let entered = (|| {
            ensure_directory(&context.global_dir, dir)?;
            let lease = ExecutionLease::claim(collection, target)?;
            if let Some(previous) = &previous {
                if read_owner(dir)?.as_ref() != Some(previous) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "managed resume owner changed while claiming execution",
                    ));
                }
            } else if dir.join("run.json").exists()
                || dir.join("agentiflow.json").exists()
                || std::fs::symlink_metadata(dir.join(FILE_NAME)).is_ok()
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "managed execution refuses an existing run identity",
                ));
            }
            guard.record_storage_root("execution", dir)?;
            for collection in ["runs", "agentiflows"] {
                let root = context.global_dir.join(collection);
                if dir.parent() == Some(root.as_path()) {
                    guard.record_storage_root(collection, &root)?;
                }
            }
            write_owner(dir, Some(&owner))?;
            guard.set_running(Some(std::process::id()))?;
            Ok::<_, io::Error>(lease)
        })();
        let lease = match entered {
            Ok(lease) => lease,
            Err(error) => {
                // No provider or run body has been polled. Preserve the first
                // failure even if recording this known refusal also fails.
                let _ = guard.terminal("spawn_failed");
                return Err(error);
            }
        };
        drop(guard);
        Ok(Some(Self {
            context: child,
            owner,
            _lease: lease,
        }))
    }

    pub fn finish(&self, outcome: &str) -> io::Result<()> {
        self.context.finish(&self.owner, outcome)
    }
}

/// Ensure only descendants of the storage root, without following links while
/// creating a missing run directory. The root itself is trusted configuration
/// and is resolved once (it may be an alias such as macOS's `/var`); `dir` may
/// be spelled under it or under its canonical form.
#[cfg(unix)]
pub(crate) fn ensure_directory(global: &Path, dir: &Path) -> io::Result<()> {
    use rustix::fs::{mkdirat, openat, Mode, OFlags};
    use std::{fs::File, path::Component};
    let (canonical, relative) =
        crate::retention_lease::split_beneath(global, dir).map_err(|error| {
            if error.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "execution directory is outside managed storage",
                )
            } else {
                error
            }
        })?;
    let mut parent = crate::retention_lease::open_directory(&canonical)?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid execution directory",
            ));
        };
        match mkdirat(&parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(error) => return Err(error.into()),
        }
        parent = File::from(openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?);
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn ensure_directory(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "managed execution ownership requires Unix",
    ))
}

/// Create the exact run directory inside managed storage and publish an entry
/// stamp. Repeated agent rounds use distinct journal intents, with this sidecar
/// identifying only the most recently entered actual execution.
pub fn write_owner_within(global: &Path, dir: &Path, owner: Option<&OwnerStamp>) -> io::Result<()> {
    ensure_directory(global, dir)?;
    write_owner(dir, owner)
}

/// Resolve intentional existing aliases once, then create only the missing
/// normal components without following links. The journal records the actual
/// transcript directory, including project roots outside RUPU_HOME. This is
/// not a user-supplied path discovery API; the caller records the returned
/// physical directory, never the alias it was given.
pub fn prepare_storage_directory(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut ancestor = absolute.as_path();
    let mut missing = Vec::new();
    while !ancestor.try_exists()? {
        if missing.len() >= 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "transcript directory nesting exceeds limit",
            ));
        }
        let name = ancestor.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid transcript directory")
        })?;
        missing.push(name.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid transcript directory")
        })?;
    }
    let root = ancestor.canonicalize()?;
    let mut directory = root.clone();
    for name in missing.into_iter().rev() {
        directory.push(name);
    }
    ensure_directory(&root, &directory)?;
    Ok(directory)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: String,
    owner: Option<OwnerStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript_path: Option<PathBuf>,
}

/// Exact execution provenance. A legacy sidecar can carry an owner without a
/// transcript binding; consumers must not infer one from inherited roots or IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionBinding {
    pub owner: Option<OwnerStamp>,
    pub transcript_path: Option<PathBuf>,
}

/// Read only a bounded, ordinary, single-link sidecar without following links.
/// This returns provenance; callers must compare it with the private journal.
#[cfg(unix)]
pub fn read_owner(dir: &Path) -> io::Result<Option<OwnerStamp>> {
    read_binding(dir).map(|binding| binding.owner)
}

/// Read the owner and its optional exact transcript as one atomic sidecar.
#[cfg(unix)]
pub fn read_binding(dir: &Path) -> io::Result<ExecutionBinding> {
    use rustix::fs::{openat, Mode, OFlags};
    use std::{fs::File, io::Read, os::unix::fs::MetadataExt};
    // The collection is trusted configuration; the run directory is not
    // followed when it is a link.
    let root = crate::retention_lease::open_directory_in_parent(dir)?;
    let fd = openat(
        &root,
        FILE_NAME,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let mut file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid managed execution sidecar",
        ));
    }
    let mut bytes = Vec::new();
    file.by_ref().take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "managed execution sidecar exceeds limit",
        ));
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.schema != SCHEMA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported managed execution schema",
        ));
    }
    if let Some(path) = &record.transcript_path {
        validate_transcript_path(path)?;
        if record
            .owner
            .as_ref()
            .is_none_or(|owner| owner.kind != "agent_run")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "transcript binding requires an exact agent owner",
            ));
        }
    }
    Ok(ExecutionBinding {
        owner: record.owner,
        transcript_path: record.transcript_path,
    })
}

fn validate_transcript_path(path: &Path) -> io::Result<()> {
    use std::path::Component;
    if !path.is_absolute()
        || path.as_os_str().len() > 4096
        || path.file_name().is_none()
        || path
            .components()
            .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid exact agent transcript path",
        ));
    }
    Ok(())
}

/// Publish the actual transcript selected by assembly, using the locked private
/// admission receipt as authority. No filename or location is inferred from IDs.
#[cfg(unix)]
pub fn write_agent_owner(
    dir: &Path,
    admission: &mut crate::managed_work::OwnerGuard,
    transcript_path: &Path,
) -> io::Result<()> {
    let context = admission.context();
    if admission.stamp().kind != "agent_run"
        || dir.file_name().and_then(|name| name.to_str()) != Some(admission.stamp().target.as_str())
        || dir
            != context
                .global_dir
                .join("runs")
                .join(&admission.stamp().target)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "agent sidecar does not match its admitted execution",
        ));
    }
    validate_transcript_path(transcript_path)?;
    let parent = transcript_path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "transcript parent missing"))?;
    let canonical_parent = parent.canonicalize()?;
    // Require the already resolved location; don't bind an alias that can later
    // redirect lookup into a different project with the same run ID.
    if parent != canonical_parent {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "agent transcript parent must be canonical",
        ));
    }
    admission.record_storage_root("transcripts", &canonical_parent)?;
    write_record(
        dir,
        &Record {
            schema: SCHEMA.to_owned(),
            owner: Some(admission.stamp().clone()),
            transcript_path: Some(transcript_path.to_path_buf()),
        },
    )
}

/// Persist the stamp returned by a successful managed admission before publishing
/// the execution's running record. The caller must not supply an inferred owner.
#[cfg(unix)]
pub fn write_owner(dir: &Path, owner: Option<&OwnerStamp>) -> io::Result<()> {
    write_record(
        dir,
        &Record {
            schema: SCHEMA.to_owned(),
            owner: owner.cloned(),
            transcript_path: None,
        },
    )
}

#[cfg(unix)]
fn write_record(dir: &Path, record: &Record) -> io::Result<()> {
    use rustix::fs::{openat, renameat, unlinkat, AtFlags, Mode, OFlags};
    use std::{fs::File, io::Write};
    // Executions already create their normal run directory. Refuse a missing
    // or symlinked directory rather than creating an ambiguous ownership root.
    // Its collection is trusted configuration and may be reached by an alias.
    let root = crate::retention_lease::open_directory_in_parent(dir)?;
    let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "managed execution owner exceeds limit",
        ));
    }
    let temp = format!(".managed-execution-{}.tmp", ulid::Ulid::new());
    let result = (|| {
        let fd = openat(
            &root,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?;
        let mut file = File::from(fd);
        file.write_all(&bytes)?;
        file.sync_all()?;
        renameat(&root, temp.as_str(), &root, FILE_NAME)?;
        root.sync_all()
    })();
    if result.is_err() {
        let _ = unlinkat(&root, temp.as_str(), AtFlags::empty());
    }
    result
}

#[cfg(not(unix))]
pub fn read_binding(_: &Path) -> io::Result<ExecutionBinding> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "managed execution ownership requires Unix",
    ))
}
#[cfg(not(unix))]
pub fn write_agent_owner(
    _: &Path,
    _: &mut crate::managed_work::OwnerGuard,
    _: &Path,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "managed execution ownership requires Unix",
    ))
}

#[cfg(not(unix))]
pub fn read_owner(_: &Path) -> io::Result<Option<OwnerStamp>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "managed execution ownership requires Unix",
    ))
}
#[cfg(not(unix))]
pub fn write_owner(_: &Path, owner: Option<&OwnerStamp>) -> io::Result<()> {
    if owner.is_none() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "managed execution ownership requires Unix",
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A RUPU_HOME reached through a link (macOS's `/var`, a linked `~`)
    /// works when spelled through the link; a run directory, collection
    /// subtree or sidecar planted as a link inside it is still refused.
    #[test]
    fn an_aliased_root_works_and_links_inside_it_are_refused() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let global = temp.path().join("home");
        symlink(&real, &global).unwrap();
        let context =
            crate::managed_work::Context::activate(&global, "11111111-1111-4111-8111-111111111111")
                .unwrap();
        // The context holds the canonical root; the run is spelled through
        // the configured alias, as a RunStore built from it spells it.
        let run = global.join("runs").join("run_aliased");
        ensure_directory(&context.global_dir, &run).unwrap();
        ensure_directory(&global, &global.join("runs").join("run_other")).unwrap();
        write_owner(&run, None).unwrap();
        assert_eq!(read_owner(&run).unwrap(), None);
        let lease = ExecutionLease::claim(&global.join("runs"), "run_aliased").unwrap();
        drop(lease);
        let transcripts = prepare_storage_directory(&global.join("transcripts").join("a")).unwrap();
        assert_eq!(
            transcripts,
            real.canonicalize().unwrap().join("transcripts/a")
        );
        assert!(transcripts.is_dir());

        // A run directory planted as a link is refused, its target untouched.
        let elsewhere = tempfile::tempdir().unwrap();
        let planted = global.join("runs").join("run_planted");
        symlink(elsewhere.path(), &planted).unwrap();
        assert!(write_owner(&planted, None).is_err());
        assert!(read_owner(&planted).is_err());
        assert!(ExecutionLease::claim(&global.join("runs"), "run_planted").is_err());
        assert!(ensure_directory(&global, &planted.join("nested")).is_err());
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        // So is a link standing in for a rupu-owned directory below the root.
        symlink(elsewhere.path(), global.join("sessions")).unwrap();
        assert!(ensure_directory(&global, &global.join("sessions").join("s1")).is_err());
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        // And a directory outside the root is never adopted.
        assert_eq!(
            ensure_directory(&global, elsewhere.path())
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn exact_agent_binding_does_not_infer_an_inherited_transcript_root() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            temp.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let first = context.global_dir.join("project-a/transcripts");
        let second = context.global_dir.join("project-b/transcripts");
        ensure_directory(&context.global_dir, &first).unwrap();
        ensure_directory(&context.global_dir, &second).unwrap();
        let mut parent = context.begin("workflow_run", "workflow_one").unwrap();
        parent.record_storage_root("transcripts", &second).unwrap();
        parent.set_running(Some(std::process::id())).unwrap();
        let parent_context = parent.context();
        drop(parent);
        let mut agent = parent_context.begin("agent_run", "run_shared").unwrap();
        let owner = agent.stamp().clone();
        let directory = context.global_dir.join("runs/run_shared");
        ensure_directory(&context.global_dir, &directory).unwrap();
        let actual = first.join("lead-round-3.jsonl");
        write_agent_owner(&directory, &mut agent, &actual).unwrap();
        drop(agent);
        let binding = read_binding(&directory).unwrap();
        assert_eq!(binding.owner, Some(owner.clone()));
        assert_eq!(binding.transcript_path.as_deref(), Some(actual.as_path()));
        assert_ne!(
            binding.transcript_path,
            Some(second.join("run_shared.jsonl"))
        );
        assert_eq!(read_owner(&directory).unwrap(), Some(owner.clone()));
        let record = context.intent_record(&owner.intent_id).unwrap();
        assert!(record
            .storage_roots
            .iter()
            .any(|root| root.kind == "transcripts" && root.path == first));
        assert!(record
            .storage_roots
            .iter()
            .any(|root| root.kind == "transcripts" && root.path == second));
    }

    #[test]
    fn mismatched_agent_execution_cannot_replace_a_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            temp.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let mut agent = context.begin("agent_run", "run_one").unwrap();
        let other = context.global_dir.join("runs/run_other");
        ensure_directory(&context.global_dir, &other).unwrap();
        write_owner(&other, None).unwrap();
        let before = std::fs::read(other.join(FILE_NAME)).unwrap();
        let transcript = context.global_dir.join("run_one.jsonl");
        assert_eq!(
            write_agent_owner(&other, &mut agent, &transcript)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(other.join(FILE_NAME)).unwrap(), before);
        assert!(read_binding(&other).unwrap().transcript_path.is_none());
    }

    #[test]
    fn transcript_binding_requires_agent_owner_and_absolute_path() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let invalid = serde_json::json!({"schema": SCHEMA, "owner": null, "transcript_path": canonical.join("run.jsonl")});
        std::fs::write(
            canonical.join(FILE_NAME),
            serde_json::to_vec(&invalid).unwrap(),
        )
        .unwrap();
        assert!(read_binding(&canonical).is_err());
        assert!(validate_transcript_path(Path::new("relative/run.jsonl")).is_err());
        assert!(validate_transcript_path(&canonical.join("../run.jsonl")).is_err());
        write_owner(&canonical, None).unwrap();
        assert_eq!(
            read_binding(&canonical).unwrap(),
            ExecutionBinding {
                owner: None,
                transcript_path: None
            }
        );
    }
    #[test]
    fn explicit_unowned_entry_is_distinct_from_missing_legacy_record() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        assert_eq!(
            read_owner(&canonical).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        write_owner(&canonical, None).unwrap();
        assert!(read_owner(&canonical).unwrap().is_none());
    }
    #[test]
    fn refuses_linked_or_oversize_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(FILE_NAME)).unwrap();
        assert!(read_owner(&canonical).is_err());
        std::fs::remove_file(dir.path().join(FILE_NAME)).unwrap();
        std::fs::write(
            dir.path().join(FILE_NAME),
            vec![b' '; MAX_BYTES as usize + 1],
        )
        .unwrap();
        assert!(read_owner(&canonical).is_err());
    }

    #[tokio::test]
    async fn entered_run_is_recorded_before_work_and_fence_blocks_a_new_entry() {
        let root = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            root.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let canonical = root.path().canonicalize().unwrap();
        let dir = canonical.join("runs/run_first");
        let entry = crate::managed_work::scope(Some(context.clone()), async {
            Entry::begin("workflow_run", "run_first", &dir, false)
                .unwrap()
                .unwrap()
        })
        .await;
        assert_eq!(read_owner(&dir).unwrap(), Some(entry.owner.clone()));
        let snapshot = context.snapshot(100).unwrap();
        assert_eq!(snapshot.total_unresolved, 1);
        context.fence().unwrap();
        assert!(crate::managed_work::scope(Some(context), async {
            Entry::begin(
                "workflow_run",
                "run_second",
                &canonical.join("runs/run_second"),
                false,
            )
        })
        .await
        .is_err());
        entry.finish("completed").unwrap();
    }

    #[tokio::test]
    async fn managed_resume_refuses_legacy_and_unclaimed_external_entry_preserves_owner() {
        let root = tempfile::tempdir().unwrap();
        let context = crate::managed_work::Context::activate(
            root.path(),
            "22222222-2222-4222-8222-222222222222",
        )
        .unwrap();
        let dir = root
            .path()
            .canonicalize()
            .unwrap()
            .join("runs/run_existing");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.json"), b"{}").unwrap();
        assert!(crate::managed_work::scope(Some(context.clone()), async {
            Entry::begin("workflow_run", "run_existing", &dir, true)
        })
        .await
        .is_err());
        std::fs::remove_file(dir.join("run.json")).unwrap();
        let entry = crate::managed_work::scope(Some(context), async {
            Entry::begin("workflow_run", "run_existing", &dir, false)
                .unwrap()
                .unwrap()
        })
        .await;
        crate::managed_work::scope(None, async {
            assert!(Entry::begin("workflow_run", "run_existing", &dir, true)
                .unwrap()
                .is_none());
        })
        .await;
        assert_eq!(read_owner(&dir).unwrap(), Some(entry.owner.clone()));
        assert_eq!(entry.context.snapshot(100).unwrap().total_unresolved, 1);
        entry.finish("completed").unwrap();
    }

    #[tokio::test]
    async fn competing_entry_and_crash_retry_cannot_replace_unresolved_owner() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().canonicalize().unwrap();
        let context =
            crate::managed_work::Context::activate(&global, "77777777-7777-4777-8777-777777777777")
                .unwrap();
        let dir = global.join("runs/run_unpublished");
        crate::managed_work::scope(Some(context.clone()), async {
            let first = Entry::begin("workflow_run", "run_unpublished", &dir, false)
                .unwrap()
                .unwrap();
            let expected = first.owner.clone();
            assert!(Entry::begin("workflow_run", "run_unpublished", &dir, false).is_err());
            assert_eq!(read_owner(&dir).unwrap(), Some(expected.clone()));
            // A crashed publisher has no run.json, but its durable sidecar is
            // still an unresolved identity and cannot become a fresh run.
            drop(first);
            assert!(!dir.join("run.json").exists());
            assert!(Entry::begin("workflow_run", "run_unpublished", &dir, false).is_err());
            assert_eq!(read_owner(&dir).unwrap(), Some(expected));
            assert_eq!(context.snapshot(100).unwrap().total_unresolved, 1);
        })
        .await;
    }
}

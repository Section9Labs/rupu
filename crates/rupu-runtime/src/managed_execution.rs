//! Ownership recorded at execution entry, independently of a launching process.
//! A missing sidecar is legacy/unknown. An explicit `None` records an unowned
//! entry, so a later external resume cannot borrow an earlier managed stamp.
use crate::managed_work::OwnerStamp;
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

pub const FILE_NAME: &str = "managed-execution.json";
const SCHEMA: &str = "rupu.managed_execution.v1";
const MAX_BYTES: u64 = 8192;

/// A foreground execution's own durable intent. Dropping an entry never
/// claims it finished: aborted futures and process crashes remain unresolved.
pub struct Entry {
    pub context: crate::managed_work::Context,
    pub owner: OwnerStamp,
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
            if dir.is_dir() {
                write_owner(dir, None)?;
            }
            return Ok(None);
        };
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
        } else if dir.join("run.json").exists() || dir.join("agentiflow.json").exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "managed execution refuses an existing run identity",
            ));
        } else {
            None
        };
        let mut guard = match previous {
            Some(previous) => context.begin_continuation(&previous, kind, target)?,
            None => context.begin(kind, target)?,
        };
        let owner = guard.stamp().clone();
        let child = guard.context();
        ensure_directory(&context.global_dir, dir)?;
        guard.record_storage_root("execution", dir)?;
        write_owner(dir, Some(&owner))?;
        guard.set_running(Some(std::process::id()))?;
        drop(guard);
        Ok(Some(Self {
            context: child,
            owner,
        }))
    }

    pub fn finish(&self, outcome: &str) -> io::Result<()> {
        self.context.finish(&self.owner, outcome)
    }
}

/// Ensure only descendants of the canonical storage root, without following
/// links while creating a missing run directory.
#[cfg(unix)]
pub(crate) fn ensure_directory(global: &Path, dir: &Path) -> io::Result<()> {
    use rustix::fs::{mkdirat, openat, Mode, OFlags};
    use std::{fs::File, path::Component};
    let relative = dir.strip_prefix(global).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "execution directory is outside managed storage",
        )
    })?;
    let mut parent = crate::retention_lease::open_directory(global)?;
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

/// Prepare a launch-authorized absolute transcript directory without resolving
/// symlinks. This is not a user-supplied path discovery API.
pub fn prepare_storage_directory(dir: &Path) -> io::Result<()> {
    ensure_directory(Path::new("/"), dir)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: String,
    owner: Option<OwnerStamp>,
}

/// Read only a bounded, ordinary, single-link sidecar without following links.
/// This returns provenance; callers must compare it with the private journal.
#[cfg(unix)]
pub fn read_owner(dir: &Path) -> io::Result<Option<OwnerStamp>> {
    use rustix::fs::{openat, Mode, OFlags};
    use std::{fs::File, io::Read, os::unix::fs::MetadataExt};
    let root = crate::retention_lease::open_directory(dir)?;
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
    Ok(record.owner)
}

/// Persist the stamp returned by a successful managed admission before publishing
/// the execution's running record. The caller must not supply an inferred owner.
#[cfg(unix)]
pub fn write_owner(dir: &Path, owner: Option<&OwnerStamp>) -> io::Result<()> {
    use rustix::fs::{openat, renameat, unlinkat, AtFlags, Mode, OFlags};
    use std::{fs::File, io::Write};
    // Executions already create their normal run directory. Refuse a missing
    // or symlinked directory rather than creating an ambiguous ownership root.
    let root = crate::retention_lease::open_directory(dir)?;
    let record = Record {
        schema: SCHEMA.to_owned(),
        owner: owner.cloned(),
    };
    let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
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
    #[test]
    fn explicit_unowned_entry_is_distinct_from_missing_legacy_record() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_owner(dir.path()).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        write_owner(dir.path(), None).unwrap();
        assert!(read_owner(dir.path()).unwrap().is_none());
    }
    #[test]
    fn refuses_linked_or_oversize_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(FILE_NAME)).unwrap();
        assert!(read_owner(dir.path()).is_err());
        std::fs::remove_file(dir.path().join(FILE_NAME)).unwrap();
        std::fs::write(
            dir.path().join(FILE_NAME),
            vec![b' '; MAX_BYTES as usize + 1],
        )
        .unwrap();
        assert!(read_owner(dir.path()).is_err());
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
    async fn managed_resume_refuses_a_legacy_record_and_external_entry_clears_ownership() {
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
        entry.finish("completed").unwrap();
        crate::managed_work::scope(None, async {
            assert!(Entry::begin("workflow_run", "run_existing", &dir, true)
                .unwrap()
                .is_none());
        })
        .await;
        assert!(read_owner(&dir).unwrap().is_none());
    }
}

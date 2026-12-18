//! Cross-process coordination for supported archived-data lifecycle mutations.
//!
//! The lock lives directly under RUPU_HOME, outside every prunable collection.
//! Acquire it once, before resolving archived ownership, and hold it through
//! the operation. This is NOT reentrant: a holder must not call a prune entry
//! point that acquires it again. It is an advisory lease, not a filesystem
//! transaction and not protection against old binaries or arbitrary writers.
//!
//! Existing session compaction/settings locks retain their own purpose. The
//! lifecycle lease is always outermost; it never waits for another lifecycle
//! holder, so a busy caller fails before changing archived data.
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

/// Dropping the held file releases the advisory lease.
#[derive(Debug)]
pub struct RetentionLease {
    _lock: File,
    _root: File,
}

impl Drop for RetentionLease {
    fn drop(&mut self) {
        // A fork can retain the open-file description until exec. End this
        // owner's lease explicitly instead of waiting for every copy to close.
        #[cfg(unix)]
        let _ = rustix::fs::flock(&self._lock, rustix::fs::FlockOperation::Unlock);
    }
}

impl RetentionLease {
    /// Acquire the exact configured global root's lease without waiting.
    ///
    /// The configured root may itself be an intentional filesystem alias; it
    /// is resolved once. Every component of that canonical path and the final
    /// lock file is then opened without following symlinks. The opened file
    /// must be a single-link, empty regular file. No containing directory is
    /// created, no existing content is truncated, and `WouldBlock` is never
    /// converted into permission to continue unlocked.
    #[cfg(unix)]
    pub fn try_acquire(global: &Path) -> io::Result<Self> {
        use rustix::fs::{flock, fstat, statat, AtFlags, FileType, FlockOperation, Mode, OFlags};
        let canonical = global.canonicalize()?;
        let root = open_directory(&canonical)?;
        let opened_root = root.metadata()?;
        let fd = open_or_create_at(
            &root,
            "retention.lifecycle.lock",
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?;
        let stat = fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 1
            || stat.st_size != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "retention lifecycle lock must be an empty, single-link regular file",
            ));
        }
        flock(&fd, FlockOperation::NonBlockingLockExclusive).map_err(|error| {
            if error == rustix::io::Errno::WOULDBLOCK || error == rustix::io::Errno::AGAIN {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another archived-data lifecycle operation is in progress",
                )
            } else {
                error.into()
            }
        })?;
        // Refuse a lock pathname replaced while its old inode was opened.
        let named = statat(&root, "retention.lifecycle.lock", AtFlags::SYMLINK_NOFOLLOW)?;
        if named.st_dev != stat.st_dev
            || named.st_ino != stat.st_ino
            || FileType::from_raw_mode(named.st_mode) != FileType::RegularFile
            || named.st_nlink != 1
            || named.st_size != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "retention lifecycle lock changed during acquisition",
            ));
        }
        use std::os::unix::fs::MetadataExt;
        let current_root = open_directory(&canonical)?.metadata()?;
        if current_root.dev() != opened_root.dev() || current_root.ino() != opened_root.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "retention lifecycle root changed during acquisition",
            ));
        }
        Ok(Self {
            _lock: File::from(fd),
            _root: root,
        })
    }

    #[cfg(not(unix))]
    pub fn try_acquire(_global: &Path) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "guarded retention lifecycle is supported only on Unix",
        ))
    }

    /// Existing CLI/library entry points preserve non-Unix behavior; the new
    /// destructive protocol must remain capability-gated off there. Unix
    /// callers get the same fail-closed lease used by the new executor.
    pub fn for_legacy(global: &Path) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            Self::try_acquire(global).map(Some)
        }
        #[cfg(not(unix))]
        {
            let _ = global;
            Ok(None)
        }
    }
}

/// Open `path` — `root` itself or a directory below it — without following a
/// symlink anywhere below `root`.
///
/// `root` is a trusted, configured location (RUPU_HOME, a run collection, a
/// session directory): it may legitimately reach its target through an alias
/// — macOS's default temporary directory sits under `/var -> /private/var`,
/// and a user may point RUPU_HOME (or `~`) through a link — so it is resolved
/// once. The components below it are the ones rupu creates and owns, so each
/// is opened with `O_NOFOLLOW`: a link planted inside rupu-owned storage is
/// still refused.
#[cfg(unix)]
pub fn open_directory_beneath(root: &Path, path: &Path) -> io::Result<File> {
    use rustix::fs::{openat, Mode, OFlags};
    use std::path::Component;
    let (canonical, below) = split_beneath(root, path)?;
    let mut dir = open_directory(&canonical)?;
    for component in below.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid directory component below a trusted root",
            ));
        };
        dir = File::from(openat(
            &dir,
            name,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
    }
    Ok(dir)
}

/// Open `path` with its parent as the trusted root: only the final component
/// (a run, session or queue directory rupu created) must not be a symlink.
#[cfg(unix)]
pub fn open_directory_in_parent(path: &Path) -> io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "directory has no parent"))?;
    open_directory_beneath(parent, path)
}

/// `root` resolved once, and the part of `path` below it.
///
/// `path` is usually spelled under `root` itself; it may also be spelled
/// through another alias of the same directory (a canonical root with a path
/// built from the configured one, or the reverse). Then the SHORTEST ancestor
/// of `path` that resolves to `root` is taken as the root, so a link planted
/// deeper inside the tree that points back at the root is never mistaken for
/// it: it stays below the root and is refused by the no-follow walk.
pub fn split_beneath<'a>(root: &Path, path: &'a Path) -> io::Result<(PathBuf, &'a Path)> {
    if !root.is_absolute() || !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "trusted root and path must be absolute",
        ));
    }
    let canonical = root.canonicalize()?;
    if let Ok(below) = path.strip_prefix(root) {
        return Ok((canonical, below));
    }
    if let Ok(below) = path.strip_prefix(&canonical) {
        return Ok((canonical, below));
    }
    let mut ancestors: Vec<&Path> = path.ancestors().collect();
    ancestors.reverse();
    for ancestor in ancestors {
        match ancestor.canonicalize() {
            Ok(resolved) if resolved == canonical => {
                let below = path.strip_prefix(ancestor).map_err(io::Error::other)?;
                return Ok((canonical, below));
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "path is outside its trusted root",
    ))
}

/// Open the regular file `name` in `dir`, creating it when absent, with
/// `flags` (which must not carry `CREATE` / `EXCL`) — for lock files that many
/// writers open at once.
///
/// A plain `O_CREAT` open is not safe for that on macOS: when two threads or
/// processes create the same new name at the same moment, the loser's open
/// can fail with `ENOENT` although nothing removed anything. An exclusive
/// create cannot race that way: it either creates the file or reports
/// `EEXIST`, and then the file is opened without `O_CREAT`. A file removed
/// between those two opens is created again. `O_EXCL` never follows a link,
/// and `flags` decides whether the second open does (`NOFOLLOW`).
#[cfg(unix)]
pub fn open_or_create_at<Fd: rustix::fd::AsFd, P: rustix::path::Arg + Copy>(
    dir: Fd,
    name: P,
    flags: rustix::fs::OFlags,
    mode: rustix::fs::Mode,
) -> io::Result<rustix::fd::OwnedFd> {
    use rustix::{
        fs::{openat, Mode, OFlags},
        io::Errno,
    };
    const ATTEMPTS: usize = 64;
    debug_assert!(!flags.intersects(OFlags::CREATE | OFlags::EXCL));
    for _ in 0..ATTEMPTS {
        match openat(&dir, name, flags | OFlags::CREATE | OFlags::EXCL, mode) {
            Ok(fd) => return Ok(fd),
            Err(Errno::EXIST) => (),
            Err(error) => return Err(error.into()),
        }
        match openat(&dir, name, flags, Mode::empty()) {
            Ok(fd) => return Ok(fd),
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Interrupted,
        "lock file kept being removed while opening it",
    ))
}

/// Open `path`, which must already be canonical (every component is opened
/// without following symlinks, the root included). A path that may be spelled
/// through an alias of its trusted root goes through
/// [`open_directory_beneath`] instead.
#[cfg(unix)]
pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    use std::path::Component;
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "retention root must be absolute",
        ));
    }
    let flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut dir = open("/", flags, Mode::empty())?;
    for component in path.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(name) => {
                dir = openat(&dir, name, flags, Mode::empty())?;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid retention root component",
                ))
            }
        }
    }
    Ok(File::from(dir))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn lease_is_exclusive_and_released_without_nested_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let held = RetentionLease::try_acquire(tmp.path()).unwrap();
        assert_eq!(
            RetentionLease::try_acquire(tmp.path()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);
        RetentionLease::try_acquire(tmp.path()).unwrap();
    }

    #[test]
    fn lease_refuses_symlink_hardlink_directory_and_nonempty_file() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("retention.lifecycle.lock");
        let outside = tmp.path().join("outside");
        fs::write(&outside, "preserve").unwrap();
        symlink(&outside, &lock).unwrap();
        assert!(RetentionLease::try_acquire(tmp.path()).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"preserve");
        fs::remove_file(&lock).unwrap();
        fs::write(&outside, "").unwrap();
        fs::hard_link(&outside, &lock).unwrap();
        assert!(RetentionLease::try_acquire(tmp.path()).is_err());
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        assert!(RetentionLease::try_acquire(tmp.path()).is_err());
        fs::remove_dir(&lock).unwrap();
        fs::write(&lock, "not a lock").unwrap();
        assert!(RetentionLease::try_acquire(tmp.path()).is_err());
        assert_eq!(fs::read(&lock).unwrap(), b"not a lock");
    }

    /// `<tmp>/real/a/b` and `<tmp>/alias -> real`: a configured root reached
    /// through a link, as RUPU_HOME under macOS's `/var` or a linked `~` is.
    fn aliased_tree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir_all(real.join("a").join("b")).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&real, &alias).unwrap();
        (tmp, real, alias)
    }

    #[test]
    fn a_root_reached_through_a_symlink_opens_beneath_it() {
        let (_tmp, real, alias) = aliased_tree();
        let expected = fs::metadata(real.join("a").join("b")).unwrap();
        // Spelled under the alias, under the canonical root, or mixed.
        let canonical = real.canonicalize().unwrap();
        for (root, path) in [
            (&alias, alias.join("a").join("b")),
            (&canonical, alias.join("a").join("b")),
            (&alias, canonical.join("a").join("b")),
            (&alias, alias.clone()),
        ] {
            let opened = open_directory_beneath(root, &path)
                .unwrap()
                .metadata()
                .unwrap();
            if path != alias {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(
                    (opened.dev(), opened.ino()),
                    (expected.dev(), expected.ino())
                );
            }
        }
        open_directory_in_parent(&alias.join("a")).unwrap();
        RetentionLease::try_acquire(&alias).unwrap();
    }

    #[test]
    fn a_symlink_inside_the_tree_is_refused() {
        let (_tmp, real, alias) = aliased_tree();
        let elsewhere = tempfile::tempdir().unwrap();
        // A link planted below the root, pointing out of the tree...
        symlink(elsewhere.path(), real.join("a").join("out")).unwrap();
        // ...or back at the root itself, which must not be taken for it.
        symlink(&real, real.join("a").join("back")).unwrap();
        for path in [
            alias.join("a").join("out"),
            alias.join("a").join("back").join("a"),
        ] {
            assert!(open_directory_beneath(&alias, &path).is_err(), "{path:?}");
            assert!(open_directory_beneath(&real, &path).is_err(), "{path:?}");
        }
        let canonical = real.canonicalize().unwrap();
        assert!(open_directory_beneath(&canonical, &canonical.join("a").join("back")).is_err());
        assert!(open_directory_in_parent(&alias.join("a").join("out")).is_err());
        // The canonical-path walk still refuses any link at all.
        assert!(open_directory(&alias).is_err());
        // A path outside the root is refused, not resolved.
        assert_eq!(
            open_directory_beneath(&alias, elsewhere.path())
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(open_directory_beneath(&alias, &alias.join("a").join("..").join("a")).is_err());
    }

    #[test]
    fn lease_refuses_fifo_without_waiting_for_a_reader() {
        let tmp = tempfile::tempdir().unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(tmp.path().join("retention.lifecycle.lock"))
            .status();
        if !made.is_ok_and(|status| status.success()) {
            eprintln!("mkfifo unavailable; skipping FIFO fixture");
            return;
        }
        let root = tmp.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(RetentionLease::try_acquire(&root).is_err());
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("FIFO open blocked"));
    }

    #[test]
    fn independent_roots_do_not_block_each_other_and_missing_root_is_not_created() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let _one = RetentionLease::try_acquire(first.path()).unwrap();
        let _two = RetentionLease::try_acquire(second.path()).unwrap();
        let missing = first.path().join("missing");
        assert!(RetentionLease::try_acquire(&missing).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn legacy_session_dry_run_does_not_take_the_mutation_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let held = RetentionLease::try_acquire(tmp.path()).unwrap();
        let report =
            crate::sessions::prune_archived_sessions(tmp.path(), Some("0s"), true, &mut |_| {})
                .unwrap();
        assert!(report.is_empty());
        assert!(crate::sessions::prune_archived_sessions(
            tmp.path(),
            Some("0s"),
            false,
            &mut |_| {}
        )
        .is_err());
        drop(held);
        assert!(crate::sessions::prune_archived_sessions(
            tmp.path(),
            Some("0s"),
            false,
            &mut |_| {}
        )
        .unwrap()
        .is_empty());
    }

    // Invoked as a separate test process by the test below. Normal suite runs
    // have no probe root and return immediately, with no filesystem effects.
    #[test]
    fn child_process_lease_probe() {
        let Some(root) = std::env::var_os("RUPU_RETENTION_LEASE_TEST_ROOT") else {
            return;
        };
        let should_block = std::env::var_os("RUPU_RETENTION_LEASE_TEST_BLOCKED").is_some();
        let result = RetentionLease::try_acquire(Path::new(&root));
        if should_block {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        } else {
            result.unwrap();
        }
    }

    #[test]
    fn lifecycle_lease_coordinates_an_independent_process() {
        let tmp = tempfile::tempdir().unwrap();
        let held = RetentionLease::try_acquire(tmp.path()).unwrap();
        let probe = |blocked: bool| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .arg("--exact")
                .arg("retention_lease::tests::child_process_lease_probe")
                .arg("--nocapture")
                .env("RUPU_RETENTION_LEASE_TEST_ROOT", tmp.path());
            if blocked {
                command.env("RUPU_RETENTION_LEASE_TEST_BLOCKED", "1");
            } else {
                command.env_remove("RUPU_RETENTION_LEASE_TEST_BLOCKED");
            }
            assert!(command.status().unwrap().success());
        };
        probe(true);
        drop(held);
        probe(false);
    }
}

#[cfg(all(test, unix))]
#[test]
fn dropping_lifecycle_lease_unlocks_a_duplicated_descriptor() {
    let root = tempfile::tempdir().unwrap();
    let held = RetentionLease::try_acquire(root.path()).unwrap();
    let inherited = held._lock.try_clone().unwrap();
    assert!(RetentionLease::try_acquire(root.path()).is_err());
    drop(held);
    let next = RetentionLease::try_acquire(root.path()).unwrap();
    drop(inherited);
    assert!(RetentionLease::try_acquire(root.path()).is_err());
    drop(next);
    assert!(RetentionLease::try_acquire(root.path()).is_ok());
}

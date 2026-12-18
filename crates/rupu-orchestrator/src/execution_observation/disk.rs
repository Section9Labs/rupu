//! Descriptor-anchored, bounded I/O. Lock errors never permit unlocked access.
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

#[cfg(unix)]
use rustix::fs::{self, AtFlags, FileType, FlockOperation, Mode, OFlags};

/// An exclusively acquired lock, separate from anchored directory handles.
/// Explicitly unlock on normal drop: a fork or duplicated descriptor can keep
/// the open-file description alive after this owner's File has closed.
/// Abrupt termination cannot run Drop; CLOEXEC still bounds inheritance across
/// exec, but a retained duplicate must close before crash release is complete.
#[derive(Debug)]
pub(crate) struct OwnedLock {
    file: File,
}

impl Drop for OwnedLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = fs::flock(&self.file, FlockOperation::Unlock);
    }
}

#[cfg(unix)]
pub(super) fn open_run_directory(path: &Path) -> io::Result<File> {
    use std::path::Component;
    // A configured store root may be an intentional alias. The run directory
    // itself and every component after that root must not be a symlink.
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("run directory missing"))?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("run store missing"))?
        .canonicalize()?;
    let flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut fd = fs::open("/", flags, Mode::empty())?;
    for component in parent.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(part) => fd = fs::openat(&fd, part, flags, Mode::empty())?,
            _ => return Err(io::Error::other("invalid run store path")),
        }
    }
    Ok(File::from(fs::openat(&fd, name, flags, Mode::empty())?))
}

#[cfg(unix)]
fn regular(dir: &File, name: &str, create: bool, exclusive: bool) -> io::Result<File> {
    let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mode = Mode::RUSR | Mode::WUSR;
    let file = File::from(match (create, exclusive) {
        (true, true) => fs::openat(
            dir,
            name,
            flags | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            mode,
        )?,
        // Concurrent observers create the same lock at once; see `rupu_lockfile`.
        (true, false) => rupu_lockfile::open_or_create_at(dir, name, flags | OFlags::WRONLY, mode)?,
        (false, _) => fs::openat(dir, name, flags | OFlags::RDONLY, Mode::empty())?,
    });
    verify(dir, name, &file, false)?;
    Ok(file)
}

/// The name was renamed over between our open and our check: the descriptor
/// holds the inode the name used to have. Every other identity failure (a
/// symlink, a hard link, a non-regular file) is not this error.
#[cfg(unix)]
#[derive(Debug)]
struct Replaced;
#[cfg(unix)]
impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("execution file identity invalid: replaced while it was opened")
    }
}
#[cfg(unix)]
impl std::error::Error for Replaced {}

#[cfg(unix)]
fn is_replaced(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Replaced>())
}

#[cfg(unix)]
fn verify(dir: &File, name: &str, file: &File, empty: bool) -> io::Result<()> {
    let opened = fs::fstat(file)?;
    let named = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let identity_invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "execution file identity invalid",
        )
    };
    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile
        || FileType::from_raw_mode(named.st_mode) != FileType::RegularFile
        || named.st_nlink > 1
    {
        return Err(identity_invalid());
    }
    // A rename onto the name unlinks the inode we hold. Depending on when it
    // lands we see a different inode under the name, or the inode we hold
    // with no links left (on either stat: path lookup and the stat itself are
    // not one step). Neither is accepted; the caller decides whether to reopen.
    if opened.st_dev != named.st_dev
        || opened.st_ino != named.st_ino
        || opened.st_nlink == 0
        || named.st_nlink == 0
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, Replaced));
    }
    if opened.st_nlink != 1 || (empty && opened.st_size != 0) {
        return Err(identity_invalid());
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn lock(dir: &File, name: &str, create: bool) -> io::Result<OwnedLock> {
    let file = regular(dir, name, create, false)?;
    verify(dir, name, &file, true)?;
    fs::flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    let owned = OwnedLock { file };
    verify(dir, name, &owned.file, true)?;
    Ok(owned)
}

/// Producers tolerate short observation reads, but never continue unlocked.
pub(super) fn mutation_lock(dir: &File, create: bool) -> io::Result<OwnedLock> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match lock(dir, super::MUTATION_LOCK_FILE, create) {
            Ok(file) => return Ok(file),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
pub(super) fn new_lock(dir: &File, name: &str) -> io::Result<OwnedLock> {
    let file = regular(dir, name, true, true)?;
    fs::flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    let owned = OwnedLock { file };
    verify(dir, name, &owned.file, true)?;
    Ok(owned)
}

#[cfg(unix)]
pub(super) fn is_locked(dir: &File, name: &str) -> io::Result<bool> {
    let file = regular(dir, name, false, false)?;
    verify(dir, name, &file, true)?;
    match fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            let owned = OwnedLock { file };
            verify(dir, name, &owned.file, true)?;
            Ok(false)
        }
        Err(error)
            if error == rustix::io::Errno::WOULDBLOCK || error == rustix::io::Errno::AGAIN =>
        {
            // This descriptor never acquired the lock. Closing it must not
            // call Unlock against the owner's open-file description.
            verify(dir, name, &file, true)?;
            Ok(true)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
pub(super) fn exists(dir: &File, name: &str) -> io::Result<bool> {
    match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "execution file is not regular",
                ));
            }
            Ok(true)
        }
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
pub(super) fn marker(dir: &File, name: &str) -> io::Result<()> {
    match regular(dir, name, true, true) {
        Ok(file) => {
            file.sync_all()?;
            dir.sync_all()
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let file = regular(dir, name, false, false)?;
            verify(dir, name, &file, true)
        }
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
pub(super) fn read(
    dir: &File,
    name: &str,
    max: usize,
    consumed: &mut usize,
) -> io::Result<Option<Vec<u8>>> {
    use std::os::unix::fs::MetadataExt;
    let mut file = match regular(dir, name, false, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let before = file.metadata()?;
    if before.len() > max as u64 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "execution file exceeds limit",
        ));
    }
    let mut data = Vec::new();
    let read = (&mut file).take(max as u64 + 1).read_to_end(&mut data);
    *consumed = consumed.saturating_add(data.len());
    read?;
    if data.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "execution file exceeds limit",
        ));
    }
    let after = file.metadata()?;
    if before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
    {
        // Renaming over the name unlinks the inode we hold, which changes its
        // ctime: report that as `Replaced`, an in-place change as itself.
        verify(dir, name, &file, false)?;
        return Err(io::Error::other("execution file changed during read"));
    }
    verify(dir, name, &file, false)?;
    Ok(Some(data))
}

/// How many times [`read_replaced_by_rename`] reopens a name that moved.
const REPLACED_ATTEMPTS: usize = 16;

/// [`read`] for a file another protocol replaces by rename without taking our
/// mutation lock (`run.json`, which the run store rewrites through a temporary
/// file). A rename that lands between our open and our identity check is a
/// legitimate update: reopen the name and read the new file. Any other failure
/// is returned at once, and a name that keeps moving still fails after a
/// bounded number of attempts (a few milliseconds at most). Each accepted read
/// passes every check `read` makes.
#[cfg(unix)]
pub(super) fn read_replaced_by_rename(
    dir: &File,
    name: &str,
    max: usize,
    consumed: &mut usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut attempt = 1;
    loop {
        match read(dir, name, max, consumed) {
            Err(error) if is_replaced(&error) && attempt < REPLACED_ATTEMPTS => {
                attempt += 1;
                // Under load the writer may need a slice to finish its rename.
                if attempt > 4 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                } else {
                    std::thread::yield_now();
                }
            }
            other => return other,
        }
    }
}

#[cfg(unix)]
pub(super) fn atomic_write(dir: &File, name: &str, data: &[u8]) -> io::Result<()> {
    let temporary = format!("execution-{}.tmp", ulid::Ulid::new());
    let result = (|| {
        let mut file = regular(dir, &temporary, true, true)?;
        file.write_all(data)?;
        file.sync_all()?;
        verify(dir, &temporary, &file, false)?;
        // Existing destinations must also be ordinary single-link files.
        exists(dir, name)?;
        fs::renameat(dir, &temporary, dir, name)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = fs::unlinkat(dir, &temporary, AtFlags::empty());
    }
    result
}

#[cfg(unix)]
pub(super) fn remove(dir: &File, name: &str) -> io::Result<()> {
    if exists(dir, name)? {
        fs::unlinkat(dir, name, AtFlags::empty())?;
        dir.sync_all()?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "execution observations require Unix local locks",
    ))
}
#[cfg(not(unix))]
pub(super) fn open_run_directory(_: &Path) -> io::Result<File> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn lock(_: &File, _: &str, _: bool) -> io::Result<OwnedLock> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn new_lock(_: &File, _: &str) -> io::Result<OwnedLock> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn is_locked(_: &File, _: &str) -> io::Result<bool> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn exists(_: &File, _: &str) -> io::Result<bool> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn marker(_: &File, _: &str) -> io::Result<()> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn read(_: &File, _: &str, _: usize, _: &mut usize) -> io::Result<Option<Vec<u8>>> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn read_replaced_by_rename(
    _: &File,
    _: &str,
    _: usize,
    _: &mut usize,
) -> io::Result<Option<Vec<u8>>> {
    unsupported()
}
#[cfg(not(unix))]
pub(super) fn atomic_write(_: &File, _: &str, _: &[u8]) -> io::Result<()> {
    unsupported()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn owned_locks_unlock_with_duplicates_and_old_close_preserves_new_owner() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        for name in [
            super::super::OWNER_LOCK_FILE,
            super::super::MUTATION_LOCK_FILE,
            "execution-generation-duplicate-fixture.lock",
        ] {
            let owned = if name == super::super::MUTATION_LOCK_FILE {
                mutation_lock(&dir, true).unwrap()
            } else if name == super::super::OWNER_LOCK_FILE {
                lock(&dir, name, true).unwrap()
            } else {
                new_lock(&dir, name).unwrap()
            };
            let retained_duplicate = owned.file.try_clone().unwrap();
            assert!(is_locked(&dir, name).unwrap());
            drop(owned);
            // The duplicate is still open. Only explicit Unlock permits a
            // new owner to acquire this same inode now.
            let next = lock(&dir, name, false).unwrap();
            drop(retained_duplicate);
            assert!(is_locked(&dir, name).unwrap());
            assert!(lock(&dir, name, false).is_err());
            drop(next);
            assert!(!is_locked(&dir, name).unwrap());
            let _after_probe = lock(&dir, name, false).unwrap();
        }
    }

    #[test]
    fn unsuccessful_lock_and_probe_never_unlock_the_incumbent() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        let name = super::super::OWNER_LOCK_FILE;
        let owned = lock(&dir, name, true).unwrap();
        for _ in 0..3 {
            assert!(is_locked(&dir, name).unwrap());
            assert!(
                matches!(lock(&dir, name, false), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
        }
        assert!(is_locked(&dir, name).unwrap());
        drop(owned);
        assert!(!is_locked(&dir, name).unwrap());
    }

    #[test]
    fn a_rename_over_an_open_file_is_replaced_and_is_reread() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        std::fs::write(temp.path().join("run.json"), b"old").unwrap();
        let held = regular(&dir, "run.json", false, false).unwrap();
        std::fs::write(temp.path().join("run.json.tmp"), b"new").unwrap();
        std::fs::rename(
            temp.path().join("run.json.tmp"),
            temp.path().join("run.json"),
        )
        .unwrap();
        // What a reader sees when the rename lands between its open and its
        // identity check: the held inode is no longer the name's.
        let error = verify(&dir, "run.json", &held, false).unwrap_err();
        assert!(is_replaced(&error), "{error}");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let mut bytes = 0;
        let data = read_replaced_by_rename(&dir, "run.json", 64, &mut bytes).unwrap();
        assert_eq!(data.as_deref(), Some(&b"new"[..]));
    }

    #[test]
    fn identity_failures_other_than_a_rename_are_never_retried() {
        let temp = tempfile::tempdir().unwrap();
        let dir = File::open(temp.path()).unwrap();
        std::fs::write(temp.path().join("run.json"), b"{}").unwrap();
        std::fs::hard_link(temp.path().join("run.json"), temp.path().join("alias.json")).unwrap();
        let mut bytes = 0;
        let error = read_replaced_by_rename(&dir, "run.json", 64, &mut bytes).unwrap_err();
        assert!(!is_replaced(&error), "{error}");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        std::fs::remove_file(temp.path().join("alias.json")).unwrap();
        std::os::unix::fs::symlink(temp.path().join("run.json"), temp.path().join("link.json"))
            .unwrap();
        let error = read_replaced_by_rename(&dir, "link.json", 64, &mut bytes).unwrap_err();
        assert!(!is_replaced(&error), "{error}");
    }
}

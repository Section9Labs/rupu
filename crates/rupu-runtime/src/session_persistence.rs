//! A short per-session record-write lease, independent of inference lifetime.
//!
//! Managed admission may hold its journal lease before acquiring this one.
//! This lease never acquires the journal, so writers cannot invert that order.
//! Atomic replacement alone prevents torn JSON, not two writers losing each
//! other's newly appended run records; callers merge after acquiring this lease.
use std::{fs::File, io, path::Path};

pub struct SessionPersistenceLease {
    _lock: File,
    _directory: File,
}

impl SessionPersistenceLease {
    #[cfg(unix)]
    pub fn acquire(directory: &Path) -> io::Result<Self> {
        use rustix::fs::{flock, fstat, statat, AtFlags, FileType, FlockOperation, Mode, OFlags};
        let canonical = directory.canonicalize()?;
        let directory = crate::retention_lease::open_directory(&canonical)?;
        // Every concurrent writer of this session creates-or-opens the lock
        // at once; see `open_or_create_at` for why that is not a bare O_CREAT.
        let fd = crate::retention_lease::open_or_create_at(
            &directory,
            "record.persist.lock",
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?;
        let stat = fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 1
            || stat.st_size != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session persistence lock must be an empty single-link regular file",
            ));
        }
        // The critical section is a bounded read/merge/atomic write, never a
        // provider call or an await. A competing writer must not lose its save.
        flock(&fd, FlockOperation::LockExclusive)?;
        let named = statat(&directory, "record.persist.lock", AtFlags::SYMLINK_NOFOLLOW)?;
        if named.st_dev != stat.st_dev || named.st_ino != stat.st_ino || named.st_nlink != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session persistence lock changed while acquiring",
            ));
        }
        Ok(Self {
            _lock: File::from(fd),
            _directory: directory,
        })
    }

    #[cfg(not(unix))]
    pub fn acquire(_directory: &Path) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "session persistence lease requires Unix",
        ))
    }
}

impl Drop for SessionPersistenceLease {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = rustix::fs::flock(&self._lock, rustix::fs::FlockOperation::Unlock);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, sync::mpsc, time::Duration};

    #[test]
    fn persistence_writer_waits_for_prior_writer_then_acquires() {
        let directory = tempfile::tempdir().unwrap();
        let first = SessionPersistenceLease::acquire(directory.path()).unwrap();
        let path = directory.path().to_owned();
        let (sender, receiver) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let _next = SessionPersistenceLease::acquire(&path).unwrap();
            sender.send(()).unwrap();
        });
        assert!(receiver.recv_timeout(Duration::from_millis(25)).is_err());
        drop(first);
        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        thread.join().unwrap();
    }

    /// Every concurrent writer of a new session creates the lock file at once.
    /// A bare `O_CREAT` open loses that race on macOS with `ENOENT`.
    #[test]
    fn many_writers_creating_the_lock_at_once_all_acquire_it() {
        const WRITERS: usize = 16;
        for _ in 0..40 {
            let directory = tempfile::tempdir().unwrap();
            let barrier = std::sync::Barrier::new(WRITERS);
            std::thread::scope(|scope| {
                for _ in 0..WRITERS {
                    let (barrier, path) = (&barrier, directory.path());
                    scope.spawn(move || {
                        barrier.wait();
                        drop(SessionPersistenceLease::acquire(path).unwrap());
                    });
                }
            });
            let names: Vec<_> = fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(names, ["record.persist.lock"]);
        }
    }

    #[test]
    fn persistence_refuses_symlink_and_preserves_target() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("preserve");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, directory.path().join("record.persist.lock")).unwrap();
        assert!(SessionPersistenceLease::acquire(directory.path()).is_err());
        assert_eq!(fs::read(target).unwrap(), b"keep");
    }
}

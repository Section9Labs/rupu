//! The per-session worker lease: who may start, reuse or retire a session's
//! warm worker.
//!
//! A sender holds it from the moment it decides which worker will serve its
//! turn (reuse the recorded one or spawn a new one) until the turn's request
//! file is in the queue. A worker that retires (a newer binary, or the idle
//! timeout) takes it without waiting, clears its `worker_pid`, re-checks the
//! queue and keeps it until the process exits. So a sender never hands a turn
//! to a worker that is on its way out: either it waits until the worker is
//! gone (and spawns a new one), or the worker sees its request and stays.
//!
//! Lock order: a sender may hold managed admission's journal lease before
//! this one, and [`crate::session_persistence::SessionPersistenceLease`] is
//! taken (briefly, per write) while this one is held; neither is ever held
//! while acquiring this lease.
use std::{fs::File, io, path::Path};

/// The lock file's name in the session's directory.
pub const LOCK_FILE: &str = "worker.lease.lock";

pub struct SessionWorkerLease {
    _lock: Option<File>,
}

impl SessionWorkerLease {
    /// Waits for the lease.
    pub fn acquire(directory: &Path) -> io::Result<Self> {
        Self::lock(directory, true).map(|lease| lease.expect("blocking acquire"))
    }

    /// Takes the lease only when nobody holds it: `Ok(None)` when it is held.
    pub fn try_acquire(directory: &Path) -> io::Result<Option<Self>> {
        Self::lock(directory, false)
    }

    #[cfg(unix)]
    fn lock(directory: &Path, wait: bool) -> io::Result<Option<Self>> {
        use rustix::fs::{
            flock, fstat, openat, statat, AtFlags, FileType, FlockOperation, Mode, OFlags,
        };
        std::fs::create_dir_all(directory)?;
        let canonical = directory.canonicalize()?;
        let dir = crate::retention_lease::open_directory(&canonical)?;
        let fd = openat(
            &dir,
            LOCK_FILE,
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?;
        let stat = fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 1
            || stat.st_size != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session worker lease must be an empty single-link regular file",
            ));
        }
        let operation = if wait {
            FlockOperation::LockExclusive
        } else {
            FlockOperation::NonBlockingLockExclusive
        };
        match flock(&fd, operation) {
            Ok(()) => {}
            Err(errno) if !wait && errno == rustix::io::Errno::WOULDBLOCK => return Ok(None),
            Err(errno) => return Err(errno.into()),
        }
        let named = statat(&dir, LOCK_FILE, AtFlags::SYMLINK_NOFOLLOW)?;
        if named.st_dev != stat.st_dev || named.st_ino != stat.st_ino || named.st_nlink != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session worker lease changed while acquiring",
            ));
        }
        Ok(Some(Self {
            _lock: Some(File::from(fd)),
        }))
    }

    /// Without `flock` there is nothing to coordinate with: a no-op lease.
    #[cfg(not(unix))]
    fn lock(_directory: &Path, _wait: bool) -> io::Result<Option<Self>> {
        Ok(Some(Self { _lock: None }))
    }
}

impl Drop for SessionWorkerLease {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(lock) = &self._lock {
            let _ = rustix::fs::flock(lock, rustix::fs::FlockOperation::Unlock);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_held_lease_is_not_taken_twice_and_is_free_once_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let first = SessionWorkerLease::acquire(directory.path()).unwrap();
        assert!(SessionWorkerLease::try_acquire(directory.path())
            .unwrap()
            .is_none());
        drop(first);
        assert!(SessionWorkerLease::try_acquire(directory.path())
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_waiting_acquire_gets_the_lease_once_the_holder_lets_go() {
        let directory = tempfile::tempdir().unwrap();
        let held = SessionWorkerLease::acquire(directory.path()).unwrap();
        let path = directory.path().to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _lease = SessionWorkerLease::acquire(&path).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err());
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
    }
}

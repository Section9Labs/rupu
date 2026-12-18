//! Race-free open-or-create for files many writers open at once: lock and
//! lease files, and `O_APPEND` sidecars and ledgers whose first writers may
//! arrive together.
//!
//! A plain `O_CREAT` open is not safe for that on macOS: when two threads or
//! processes create the same new name at the same moment, the loser's open can
//! fail with `ENOENT` although nothing removed anything. It shows reliably for
//! an `openat` relative to a directory descriptor (about 5% of the opens in a
//! 16-way race); absolute-path opens have not been seen to lose it, but
//! nothing documents that they cannot, so they follow the same rule. An
//! exclusive create cannot race that way: it either creates the file or
//! reports `EEXIST`, and then the file is opened without `O_CREAT`. A file
//! removed between those two opens is created again, a bounded number of
//! times.
//!
//! This crate is a leaf (no rupu dependencies) so the lowest crates that keep
//! such files — `rupu-fleet`, `rupu-coverage`, `rupu-netflow`,
//! `rupu-transcript` — share the one implementation with everything above
//! them. Every `OpenOptions::new().create(true)` on a file that more than one
//! thread or process may create goes through [`open_or_create`] (or
//! [`open_or_create_at`] for a directory-relative `rustix` open).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// How many times a file that keeps disappearing between the exclusive
/// create and the plain open is tried before giving up.
const ATTEMPTS: usize = 64;

/// Open `path` with `options`, creating the file when it is absent, without
/// the macOS `O_CREAT` race (see the crate docs).
///
/// `options` says how the file is opened (read / write / append, and on Unix
/// its creation mode and custom flags); its `create` / `create_new` settings
/// are ignored. It must allow writing (`write` or `append`), as any creating
/// open must. An existing file is opened as it is — never truncated unless
/// `options` asks for it.
pub fn open_or_create(options: &OpenOptions, path: impl AsRef<Path>) -> io::Result<File> {
    let path = path.as_ref();
    let mut exclusive = options.clone();
    exclusive.create_new(true);
    let mut existing = options.clone();
    existing.create(false).create_new(false);
    for _ in 0..ATTEMPTS {
        match exclusive.open(path) {
            Ok(file) => return Ok(file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        match existing.open(path) {
            Ok(file) => return Ok(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(removed_while_opening())
}

/// A lock file at `path`: opened for writing, created when absent, never
/// truncated. What `flock`/`fs2` locks are taken on.
pub fn open_lock(path: impl AsRef<Path>) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true);
    open_or_create(&options, path)
}

/// `path` opened for appending, created when absent.
pub fn open_append(path: impl AsRef<Path>) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true);
    open_or_create(&options, path)
}

/// Open the regular file `name` in `dir`, creating it when absent, with
/// `flags` (which must not carry `CREATE` / `EXCL`) and `mode` for a file it
/// creates — the directory-relative form of [`open_or_create`].
///
/// `O_EXCL` never follows a link, and `flags` decides whether the second open
/// does (`NOFOLLOW`).
///
/// The descriptor is always close-on-exec, as std's `OpenOptions` makes every
/// file: a lock held across a `fork`/`exec` would otherwise stay held by the
/// child for as long as it runs, and its holder's next `try_lock` would see
/// the lock busy although it had dropped it.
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
    debug_assert!(!flags.intersects(OFlags::CREATE | OFlags::EXCL));
    let flags = flags | OFlags::CLOEXEC;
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
    Err(removed_while_opening())
}

/// [`open_or_create_at`] for a path (absolute, or relative to the current
/// directory).
#[cfg(unix)]
pub fn open_or_create_path<P: rustix::path::Arg + Copy>(
    path: P,
    flags: rustix::fs::OFlags,
    mode: rustix::fs::Mode,
) -> io::Result<File> {
    open_or_create_at(rustix::fs::CWD, path, flags, mode).map(File::from)
}

fn removed_while_opening() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "file kept being removed while opening it",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Arc, Barrier};

    /// `threads` threads open the same new file at the same moment through
    /// `open`, `rounds` times over; how many opens failed.
    fn race(rounds: usize, threads: usize, open: fn(&Path) -> io::Result<File>) -> usize {
        let mut failures = 0;
        for round in 0..rounds {
            let tmp = tempfile::tempdir().unwrap();
            let path = Arc::new(tmp.path().join("f.lock"));
            let barrier = Arc::new(Barrier::new(threads));
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let (path, barrier) = (path.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        open(&path)
                    })
                })
                .collect();
            for handle in handles {
                if let Err(e) = handle.join().unwrap() {
                    eprintln!("round {round}: {e}");
                    failures += 1;
                }
            }
        }
        failures
    }

    #[test]
    fn concurrent_creators_all_open_the_one_file() {
        assert_eq!(race(100, 16, |p| open_lock(p)), 0);
        assert_eq!(race(100, 16, |p| open_append(p)), 0);
    }

    /// The open that actually loses the race on macOS: relative to a
    /// directory descriptor (a bare `O_CREAT` `openat` here fails with
    /// `ENOENT` in about 5% of these opens).
    #[cfg(unix)]
    #[test]
    fn concurrent_creators_all_open_the_one_file_at() {
        use rustix::fs::{Mode, OFlags};
        let mut failures = 0;
        for _ in 0..100 {
            let tmp = tempfile::tempdir().unwrap();
            let dir = File::open(tmp.path()).unwrap();
            let barrier = Barrier::new(16);
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..16)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            open_or_create_at(
                                &dir,
                                "x.lock",
                                OFlags::RDWR
                                    | OFlags::NOFOLLOW
                                    | OFlags::NONBLOCK
                                    | OFlags::CLOEXEC,
                                Mode::RUSR | Mode::WUSR,
                            )
                        })
                    })
                    .collect();
                for handle in handles {
                    if let Err(e) = handle.join().unwrap() {
                        eprintln!("{e}");
                        failures += 1;
                    }
                }
            });
        }
        assert_eq!(failures, 0);
    }

    #[test]
    fn an_existing_file_is_opened_as_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ledger.jsonl");
        std::fs::write(&path, "one\n").unwrap();
        open_lock(&path).unwrap();
        open_append(&path).unwrap().write_all(b"two\n").unwrap();
        let mut text = String::new();
        File::open(&path)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "one\ntwo\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_created_file_takes_the_requested_mode() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("private.lock");
        let mut options = OpenOptions::new();
        options.write(true).mode(0o600);
        let file = open_or_create(&options, &path).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// A lock opened here must not be inherited by a child the process
    /// spawns while holding it (rustix, unlike std, adds no `O_CLOEXEC`):
    /// the child would keep the `flock` after its holder dropped it. Both
    /// opens are checked: the one that creates and the one that finds it.
    #[cfg(unix)]
    #[test]
    fn a_descriptor_is_never_inherited_by_a_child() {
        use rustix::fs::{Mode, OFlags, CWD};
        use rustix::io::{fcntl_getfd, FdFlags};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.lock");
        for _ in ["creates", "finds"] {
            let fd = open_or_create_at(
                CWD,
                &path,
                OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::RUSR | Mode::WUSR,
            )
            .unwrap();
            assert!(fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC));
        }
    }

    #[test]
    fn a_missing_directory_is_reported_not_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let err = open_lock(tmp.path().join("missing/x.lock")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}

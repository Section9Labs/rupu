//! Receipt-only, descriptor-relative I/O. A detached directory or changed file
//! fails closed; no published claim is removed after an uncertain operation.
use rustix::fs::{AtFlags, Mode, OFlags};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

const DIRECTORY: &str = "session-start-receipts";
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);
const DIR: OFlags = READ.union(OFlags::DIRECTORY);

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "session creation receipt changed or is unsafe; do not retry this launch",
    )
}

#[derive(Debug)]
pub(super) struct Store {
    requested_root: PathBuf,
    canonical_root: PathBuf,
    root: File,
    directory: Mutex<Option<File>>,
}
#[derive(Debug)]
pub(super) struct Snapshot {
    metadata: Metadata,
    pub(super) bytes: Vec<u8>,
}

fn directory_at(parent: &File, name: &str) -> io::Result<File> {
    Ok(File::from(rustix::fs::openat(
        parent,
        name,
        DIR,
        Mode::empty(),
    )?))
}
fn directory_path(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let mut dir = File::from(rustix::fs::open("/", DIR, Mode::empty())?);
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => {
                dir = File::from(rustix::fs::openat(&dir, name, DIR, Mode::empty())?);
            }
            _ => return Err(invalid()),
        }
    }
    Ok(dir)
}
fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}
fn same_snapshot(a: &Metadata, b: &Metadata) -> bool {
    same_inode(a, b)
        && b.is_file()
        && b.nlink() == 1
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}
fn open_file(dir: &File, name: &str) -> io::Result<File> {
    Ok(File::from(rustix::fs::openat(
        dir,
        name,
        READ,
        Mode::empty(),
    )?))
}
fn snapshot(file: &File, limit: u64) -> io::Result<Snapshot> {
    snapshot_after(file, limit, || Ok(()))
}
// The seam lets tests deterministically mutate the opened inode before reading.
fn snapshot_after(
    file: &File,
    limit: u64,
    after_stat: impl FnOnce() -> io::Result<()>,
) -> io::Result<Snapshot> {
    let before = file.metadata()?;
    if !before.is_file() || before.nlink() != 1 || before.len() > limit {
        return Err(invalid());
    }
    after_stat()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if bytes.len() as u64 > limit
        || bytes.len() as u64 != before.len()
        || !same_snapshot(&before, &after)
    {
        return Err(invalid());
    }
    Ok(Snapshot {
        metadata: after,
        bytes,
    })
}
fn verify_entry(dir: &File, name: &str, captured: &Snapshot) -> io::Result<()> {
    let current = open_file(dir, name)?.metadata()?;
    if !same_snapshot(&captured.metadata, &current) {
        return Err(invalid());
    }
    Ok(())
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum PublishStage {
    FileSynced,
    Published,
}

impl Store {
    pub(super) fn new(root: &Path) -> io::Result<Self> {
        // Accept trusted ancestor aliases such as macOS /var, but never a
        // symlink at the configured root or anywhere below its canonical path.
        if fs::symlink_metadata(root)?.file_type().is_symlink() {
            return Err(invalid());
        }
        let canonical_root = fs::canonicalize(root)?;
        let root_file = directory_path(&canonical_root)?;
        let directory = match directory_at(&root_file, DIRECTORY) {
            Ok(dir) => Some(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let store = Self {
            requested_root: root.to_owned(),
            canonical_root,
            root: root_file,
            directory: Mutex::new(directory),
        };
        store.current_root()?;
        Ok(store)
    }
    fn current_root(&self) -> io::Result<()> {
        if fs::symlink_metadata(&self.requested_root)?
            .file_type()
            .is_symlink()
            || fs::canonicalize(&self.requested_root)? != self.canonical_root
            || !same_inode(
                &self.root.metadata()?,
                &directory_path(&self.canonical_root)?.metadata()?,
            )
        {
            return Err(invalid());
        }
        Ok(())
    }
    fn current(&self, dir: &File) -> io::Result<()> {
        self.current_root()?;
        if !same_inode(
            &dir.metadata()?,
            &directory_at(&self.root, DIRECTORY)?.metadata()?,
        ) {
            return Err(invalid());
        }
        Ok(())
    }
    fn with_directory<T>(
        &self,
        create: bool,
        operation: impl FnOnce(&File) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let mut held = self.directory.lock().map_err(|_| invalid())?;
        self.current_root()?;
        if held.is_none() {
            if create {
                match rustix::fs::mkdirat(&self.root, DIRECTORY, Mode::RWXU) {
                    Ok(()) => {}
                    Err(rustix::io::Errno::EXIST) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            match directory_at(&self.root, DIRECTORY) {
                Ok(dir) => *held = Some(dir),
                Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        let dir = held.as_ref().ok_or_else(invalid)?;
        self.current(dir)?;
        // Another caller may have just mkdirat'd this directory without yet
        // syncing its parent. Every publisher must persist that link itself.
        if create {
            self.root.sync_all()?;
        }
        let result = operation(dir)?;
        self.current(dir)?;
        Ok(Some(result))
    }
    pub(super) fn read(&self, name: &str, limit: u64) -> io::Result<Option<Snapshot>> {
        self.with_directory(false, |dir| {
            let file = match open_file(dir, name) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let value = snapshot(&file, limit)?;
            verify_entry(dir, name, &value)?;
            Ok(Some(value))
        })
        .map(Option::flatten)
    }
    pub(super) fn verify(&self, name: &str, captured: &Snapshot) -> io::Result<()> {
        self.with_directory(false, |dir| verify_entry(dir, name, captured))?
            .ok_or_else(invalid)
    }
    pub(super) fn publish(&self, name: &str, bytes: &[u8], limit: u64) -> io::Result<Snapshot> {
        self.publish_after(name, bytes, limit, |_| Ok(()))
    }
    fn publish_after(
        &self,
        name: &str,
        bytes: &[u8],
        limit: u64,
        mut hook: impl FnMut(PublishStage) -> io::Result<()>,
    ) -> io::Result<Snapshot> {
        if bytes.len() as u64 > limit {
            return Err(invalid());
        }
        self.with_directory(true, |dir| {
            let temporary = format!("pending-{}", ulid::Ulid::new());
            let mut file = File::from(rustix::fs::openat(
                dir,
                temporary.as_str(),
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )?);
            let result = (|| {
                file.write_all(bytes)?;
                file.sync_all()?;
                let written = file.metadata()?;
                hook(PublishStage::FileSynced)?;
                self.current(dir)?;
                // Confirm the staging entry still names our descriptor before
                // linking. No existing claim or completion is ever overwritten.
                let staged = open_file(dir, &temporary)?.metadata()?;
                if !same_snapshot(&written, &staged) {
                    return Err(invalid());
                }
                rustix::fs::linkat(dir, temporary.as_str(), dir, name, AtFlags::empty())?;
                rustix::fs::unlinkat(dir, temporary.as_str(), AtFlags::empty())?;
                hook(PublishStage::Published)?;
                dir.sync_all()?;
                file.rewind()?;
                let published = snapshot(&file, limit)?;
                if published.bytes != bytes {
                    return Err(invalid());
                }
                verify_entry(dir, name, &published)?;
                Ok(published)
            })();
            // Never clean up after an error: even checking the staging inode
            // then unlinking its name introduces another replacement race.
            // Private random staging files may remain for inspection; a public
            // claim is never cleared to make an uncertain launch retryable.
            result
        })?
        .ok_or_else(invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::fs_open::test_support::{mkfifo, within_deadline};
    use std::os::unix::fs::symlink;

    #[test]
    fn recovery_is_read_only_when_directory_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path()).unwrap();
        assert!(store.read("one.json", 1024).unwrap().is_none());
        assert!(!tmp.path().join(DIRECTORY).exists());
    }
    #[test]
    fn rejects_symlinked_root_and_receipt_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let actual = tmp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&actual, &alias).unwrap();
        assert!(Store::new(&alias).is_err());
        symlink(&actual, tmp.path().join(DIRECTORY)).unwrap();
        assert!(Store::new(tmp.path()).is_err());
        assert_eq!(fs::read_dir(actual).unwrap().count(), 0);
    }
    #[test]
    fn rejects_symlink_nonregular_hardlinked_and_oversized_receipts_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(DIRECTORY);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("real"), b"{}").unwrap();
        symlink(dir.join("real"), dir.join("link.json")).unwrap();
        fs::create_dir(dir.join("directory.done")).unwrap();
        fs::write(dir.join("large.json"), vec![b'x'; 1025]).unwrap();
        fs::write(dir.join("large.done"), vec![b'x'; 16385]).unwrap();
        fs::hard_link(dir.join("real"), dir.join("hard.json")).unwrap();
        assert!(mkfifo(&dir.join("fifo.done")));
        let root = tmp.path().to_owned();
        within_deadline(move || {
            let store = Store::new(&root).unwrap();
            for (name, limit) in [
                ("link.json", 1024),
                ("directory.done", 16384),
                ("large.json", 1024),
                ("large.done", 16384),
                ("hard.json", 1024),
                ("fifo.done", 16384),
            ] {
                assert!(store.read(name, limit).is_err(), "{name}");
            }
        });
    }
    #[test]
    fn bounded_snapshot_rejects_growth_and_same_size_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("receipt");
        for replacement in [vec![b'x'; 4096], b"xyz".to_vec()] {
            fs::write(&path, b"abc").unwrap();
            let file = File::open(&path).unwrap();
            assert!(snapshot_after(&file, 1024, || fs::write(&path, &replacement)).is_err());
        }
    }
    #[test]
    fn entry_recheck_rejects_same_bytes_replacement_and_late_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path()).unwrap();
        let captured = store.publish("one.json", b"abc", 1024).unwrap();
        let path = tmp.path().join(DIRECTORY).join("one.json");
        fs::write(&path, b"xyz").unwrap();
        assert!(store.verify("one.json", &captured).is_err());
        fs::write(&path, b"abc").unwrap();
        let captured = store.read("one.json", 1024).unwrap().unwrap();
        fs::rename(&path, path.with_extension("old")).unwrap();
        fs::write(&path, b"abc").unwrap();
        assert!(store.verify("one.json", &captured).is_err());
    }
    #[test]
    fn pinned_directory_replacement_rejects_reads_and_publications() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path()).unwrap();
        store.publish("one.json", b"{}", 1024).unwrap();
        let dir = tmp.path().join(DIRECTORY);
        fs::rename(&dir, tmp.path().join("detached")).unwrap();
        fs::create_dir(&dir).unwrap();
        assert!(store.read("one.json", 1024).is_err());
        assert!(store.publish("two.json", b"{}", 1024).is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }
    #[test]
    fn pinned_instance_replacement_rejects_reads_and_publications() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("instance");
        fs::create_dir(&root).unwrap();
        let store = Store::new(&root).unwrap();
        store.publish("one.json", b"{}", 1024).unwrap();
        fs::rename(&root, tmp.path().join("old-instance")).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(store.read("one.json", 1024).is_err());
        assert!(store.publish("two.json", b"{}", 1024).is_err());
        assert!(!root.join(DIRECTORY).exists());
    }
    #[test]
    fn completion_publication_never_clobbers_a_racing_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path()).unwrap();
        let path = tmp.path().join(DIRECTORY).join("one.done");
        let error = store
            .publish_after("one.done", b"new", 16384, |stage| {
                if stage == PublishStage::FileSynced {
                    fs::write(&path, b"original")?;
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(path).unwrap(), b"original");
    }
    #[test]
    fn uncertain_publication_keeps_the_claim_and_refuses_relaunch() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path()).unwrap();
        assert!(store
            .publish_after("one.json", b"{}", 1024, |stage| {
                if stage == PublishStage::Published {
                    return Err(io::Error::other("simulated fsync failure"));
                }
                Ok(())
            })
            .is_err());
        assert_eq!(store.read("one.json", 1024).unwrap().unwrap().bytes, b"{}");
        assert_eq!(
            store.publish("one.json", b"{}", 1024).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }
    #[test]
    fn directory_replacement_during_publication_never_reports_success() {
        for swap_at in [PublishStage::FileSynced, PublishStage::Published] {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::new(tmp.path()).unwrap();
            let dir = tmp.path().join(DIRECTORY);
            assert!(store
                .publish_after("one.json", b"{}", 1024, |stage| {
                    if stage == swap_at {
                        fs::rename(&dir, tmp.path().join("detached"))?;
                        fs::create_dir(&dir)?;
                    }
                    Ok(())
                })
                .is_err());
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        }
    }
    #[test]
    fn staging_rewrite_is_detected_before_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path()).unwrap();
        let dir = tmp.path().join(DIRECTORY);
        assert!(store
            .publish_after("one.json", b"abc", 1024, |stage| {
                if stage == PublishStage::FileSynced {
                    let entry = fs::read_dir(&dir)?.next().unwrap()?;
                    fs::write(entry.path(), b"xyz")?;
                }
                Ok(())
            })
            .is_err());
        assert!(!dir.join("one.json").exists());
    }
    #[test]
    fn cleanup_preserves_replaced_and_recreated_staging_entries() {
        for replace_at in [PublishStage::FileSynced, PublishStage::Published] {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::new(tmp.path()).unwrap();
            let dir = tmp.path().join(DIRECTORY);
            let mut staging = None;
            assert!(store
                .publish_after("one.json", b"abc", 1024, |stage| {
                    if stage == PublishStage::FileSynced {
                        staging = Some(fs::read_dir(&dir)?.next().unwrap()?.path());
                    }
                    if stage == replace_at {
                        let path = staging.as_ref().unwrap();
                        if stage == PublishStage::FileSynced {
                            fs::rename(path, dir.join("held-staging"))?;
                        }
                        fs::write(path, b"external")?;
                        return Err(io::Error::other("interrupted publication"));
                    }
                    Ok(())
                })
                .is_err());
            assert_eq!(fs::read(staging.unwrap()).unwrap(), b"external");
            if replace_at == PublishStage::Published {
                assert_eq!(fs::read(dir.join("one.json")).unwrap(), b"abc");
            }
        }
    }
}

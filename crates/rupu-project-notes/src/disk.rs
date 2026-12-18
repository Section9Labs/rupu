//! Descriptor-relative I/O. Never follow a note-directory, lock or manifest
//! symlink; immutable input snapshots and one atomic manifest prevent torn heads.
use crate::NotesError;
use rustix::fs::{self, FileType, Mode, OFlags};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

const MAX_MANIFEST: usize = 64 * 1024 * 1024;
fn io(e: rustix::io::Errno) -> NotesError {
    NotesError::Io(e.into())
}
fn directory(path: &Path) -> Result<File, NotesError> {
    let fd = fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io)?;
    Ok(fd.into())
}
fn same(a: &File, b: &File) -> Result<bool, NotesError> {
    let a = fs::fstat(a).map_err(io)?;
    let b = fs::fstat(b).map_err(io)?;
    Ok(a.st_dev == b.st_dev && a.st_ino == b.st_ino)
}
pub(crate) struct Anchor {
    pub path: PathBuf,
    file: File,
}
impl Anchor {
    pub fn new(path: &Path) -> Result<Self, NotesError> {
        if !path.is_absolute() {
            return Err(crate::invalid("owner path must be absolute"));
        }
        // Resolve trusted instance/check-out ancestors once; reject a symlink at
        // the supplied root itself rather than adopting a different owner.
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(NotesError::OwnerChanged);
        }
        let path = path.canonicalize()?;
        let file = directory(&path)?;
        Ok(Self { path, file })
    }
    pub fn current(&self) -> Result<(), NotesError> {
        if !same(&self.file, &directory(&self.path)?)? {
            return Err(NotesError::OwnerChanged);
        }
        Ok(())
    }
    pub fn project_dir(&self, project: &str, create: bool) -> Result<Option<File>, NotesError> {
        self.current()?;
        let Some(notes) = child(&self.file, "project-notes", create)? else {
            return Ok(None);
        };
        child(&notes, project, create)
    }
    pub fn verify_project_dir(&self, project: &str, expected: &File) -> Result<(), NotesError> {
        let current = self
            .project_dir(project, false)?
            .ok_or(NotesError::OwnerChanged)?;
        if !same(expected, &current)? {
            return Err(NotesError::OwnerChanged);
        }
        Ok(())
    }
    pub fn read_import(&self, relative: &Path, limit: usize) -> Result<Vec<u8>, NotesError> {
        let mut opened = self.open_import(relative)?;
        let snapshot = snapshot(&mut opened.file, limit)?;
        self.verify_import(&opened, &snapshot)?;
        Ok(snapshot.bytes)
    }
    fn open_import(&self, relative: &Path) -> Result<ImportFile, NotesError> {
        self.current()?;
        let components: Vec<_> = relative.components().collect();
        if components.len() < 3
            || components[0].as_os_str() != ".rupu"
            || components[1].as_os_str() != "memory"
            || components
                .iter()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(crate::invalid(
                "import source must be a file under .rupu/memory",
            ));
        }
        let mut dir = self.file.try_clone()?;
        let mut directories = Vec::new();
        for part in &components[..components.len() - 1] {
            dir = child(&dir, part.as_os_str(), false)?.ok_or(NotesError::NotFound)?;
            directories.push(dir.try_clone()?);
        }
        let file = open_file(&dir, components.last().expect("nonempty").as_os_str())?
            .ok_or(NotesError::NotFound)?;
        Ok(ImportFile {
            relative: relative.into(),
            directories,
            file,
        })
    }
    fn verify_import(
        &self,
        opened: &ImportFile,
        snapshot: &ReadSnapshot,
    ) -> Result<(), NotesError> {
        let current = self.open_import(&opened.relative)?;
        if current.directories.len() != opened.directories.len()
            || !same(&opened.file, &current.file)?
        {
            return Err(NotesError::SourceChanged);
        }
        for (before, after) in opened.directories.iter().zip(&current.directories) {
            if !same(before, after)? {
                return Err(NotesError::SourceChanged);
            }
        }
        let now = fs::fstat(&opened.file).map_err(io)?;
        if !unchanged(&snapshot.stat, &now) {
            return Err(NotesError::SourceChanged);
        }
        self.current()?;
        Ok(())
    }
}
fn child(
    parent: &File,
    name: impl AsRef<std::ffi::OsStr>,
    create: bool,
) -> Result<Option<File>, NotesError> {
    let name = name.as_ref();
    if create {
        match fs::mkdirat(parent, name, Mode::RWXU) {
            Ok(()) => {
                parent.sync_all()?;
            }
            Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(io(e)),
        }
    }
    match fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd.into())),
        Err(rustix::io::Errno::NOENT) if !create => Ok(None),
        Err(e) => Err(io(e)),
    }
}
pub(crate) struct WriteLock {
    _file: File,
}
impl Drop for WriteLock {
    fn drop(&mut self) {
        // A child process spawned meanwhile (by any thread) keeps a copy of
        // this open file description until its exec closes it, and the flock
        // belongs to the description: closing only our descriptor would leave
        // the next writer `Busy` until then. Unlock explicitly.
        let _ = fs::flock(&self._file, fs::FlockOperation::Unlock);
    }
}
impl WriteLock {
    pub fn current(&self, dir: &File) -> Result<(), NotesError> {
        let current: File = fs::openat(
            dir,
            ".lock",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(io)?
        .into();
        if !same(&self._file, &current)? {
            return Err(NotesError::OwnerChanged);
        }
        let stat = fs::fstat(&current).map_err(io)?;
        if stat.st_nlink != 1 || FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(NotesError::OwnerChanged);
        }
        Ok(())
    }
}
pub(crate) fn lock(dir: &File) -> Result<WriteLock, NotesError> {
    // Concurrent writers create `.lock` at once; see `rupu_lockfile`.
    let fd = rupu_lockfile::open_or_create_at(
        dir,
        ".lock",
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?;
    let file: File = fd.into();
    let stat = fs::fstat(&file).map_err(io)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
        return Err(NotesError::Corrupt);
    }
    match fs::flock(&file, fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(WriteLock { _file: file }),
        Err(rustix::io::Errno::WOULDBLOCK) => Err(NotesError::Busy),
        Err(e) => Err(io(e)),
    }
}
pub(crate) fn read(dir: &File) -> Result<Option<Vec<u8>>, NotesError> {
    read_file(dir, "notes.json", MAX_MANIFEST)
}
struct ImportFile {
    relative: PathBuf,
    directories: Vec<File>,
    file: File,
}
struct ReadSnapshot {
    bytes: Vec<u8>,
    stat: fs::Stat,
}
fn open_file(dir: &File, name: impl AsRef<std::ffi::OsStr>) -> Result<Option<File>, NotesError> {
    match fs::openat(
        dir,
        name.as_ref(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(fd.into())),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(io(e)),
    }
}
fn read_file(
    dir: &File,
    name: impl AsRef<std::ffi::OsStr>,
    max: usize,
) -> Result<Option<Vec<u8>>, NotesError> {
    let Some(mut file) = open_file(dir, name)? else {
        return Ok(None);
    };
    Ok(Some(snapshot(&mut file, max)?.bytes))
}
fn unchanged(before: &fs::Stat, after: &fs::Stat) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_size == after.st_size
        && before.st_mtime == after.st_mtime
        && before.st_mtime_nsec == after.st_mtime_nsec
        && before.st_ctime == after.st_ctime
        && before.st_ctime_nsec == after.st_ctime_nsec
        && after.st_nlink == 1
        && FileType::from_raw_mode(after.st_mode) == FileType::RegularFile
}
fn snapshot(file: &mut File, max: usize) -> Result<ReadSnapshot, NotesError> {
    let before = fs::fstat(&*file).map_err(io)?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1 {
        return Err(NotesError::Corrupt);
    }
    if before.st_size < 0 || before.st_size as u64 > max as u64 {
        return Err(NotesError::LimitExceeded(
            "stored or imported file bytes".into(),
        ));
    }
    let mut bytes = Vec::new();
    (&mut *file).take(max as u64 + 1).read_to_end(&mut bytes)?;
    let after = fs::fstat(&*file).map_err(io)?;
    if bytes.len() > max {
        return Err(NotesError::LimitExceeded(
            "stored or imported file bytes".into(),
        ));
    }
    if !unchanged(&before, &after) || bytes.len() as i64 != after.st_size {
        return Err(NotesError::SourceChanged);
    }
    Ok(ReadSnapshot { bytes, stat: after })
}

pub(crate) fn write(dir: &File, bytes: &[u8]) -> Result<(), NotesError> {
    if bytes.len() > MAX_MANIFEST {
        return Err(NotesError::LimitExceeded("manifest bytes".into()));
    }
    let temp = format!(".notes-{}.tmp", ulid::Ulid::new());
    let fd = fs::openat(
        dir,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(io)?;
    let mut file: File = fd.into();
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::renameat(dir, temp.as_str(), dir, "notes.json").map_err(io)?;
        dir.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::unlinkat(dir, temp.as_str(), fs::AtFlags::empty());
    }
    result
}

#[cfg(test)]
mod import_snapshot_tests {
    use super::*;
    /// Every writer of a project's notes creates `.lock` at once, relative to
    /// the directory descriptor — the open that loses the macOS `O_CREAT`
    /// race with `ENOENT`. Each writer either takes the lock or is told it
    /// is busy; none fails to open it.
    #[test]
    fn many_writers_creating_the_lock_at_once_each_take_it_or_see_it_busy() {
        const WRITERS: usize = 16;
        for _ in 0..40 {
            let temp = tempfile::tempdir().unwrap();
            let dir = File::open(temp.path()).unwrap();
            let barrier = std::sync::Barrier::new(WRITERS);
            std::thread::scope(|scope| {
                for _ in 0..WRITERS {
                    let (barrier, dir) = (&barrier, &dir);
                    scope.spawn(move || {
                        barrier.wait();
                        match lock(dir) {
                            Ok(_) | Err(NotesError::Busy) => (),
                            Err(e) => panic!("{e}"),
                        }
                    });
                }
            });
        }
    }
    #[test]
    fn replaced_import_file_with_identical_bytes_is_not_the_reviewed_handle() {
        let temp = tempfile::tempdir().unwrap();
        let root = Anchor::new(temp.path()).unwrap();
        let directory = temp.path().join(".rupu/memory");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("source.md");
        std::fs::write(&path, "same bytes").unwrap();
        let mut opened = root
            .open_import(Path::new(".rupu/memory/source.md"))
            .unwrap();
        let snapshot = snapshot(&mut opened.file, 1024).unwrap();
        std::fs::rename(&path, directory.join("old.md")).unwrap();
        std::fs::write(&path, "same bytes").unwrap();
        assert!(matches!(
            root.verify_import(&opened, &snapshot),
            Err(NotesError::SourceChanged)
        ));
    }
    #[test]
    fn replaced_import_directory_is_rejected_even_when_file_identity_is_retained() {
        let temp = tempfile::tempdir().unwrap();
        let root = Anchor::new(temp.path()).unwrap();
        let directory = temp.path().join(".rupu/memory");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("source.md"), "same bytes").unwrap();
        let mut opened = root
            .open_import(Path::new(".rupu/memory/source.md"))
            .unwrap();
        let snapshot = snapshot(&mut opened.file, 1024).unwrap();
        let old = temp.path().join(".rupu/old-memory");
        std::fs::rename(&directory, &old).unwrap();
        std::fs::create_dir(&directory).unwrap();
        std::fs::rename(old.join("source.md"), directory.join("source.md")).unwrap();
        assert!(matches!(
            root.verify_import(&opened, &snapshot),
            Err(NotesError::SourceChanged)
        ));
    }
    #[test]
    fn in_place_changes_after_read_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let root = Anchor::new(temp.path()).unwrap();
        let directory = temp.path().join(".rupu/memory");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("source.md");
        std::fs::write(&path, "before").unwrap();
        let mut opened = root
            .open_import(Path::new(".rupu/memory/source.md"))
            .unwrap();
        let snapshot = snapshot(&mut opened.file, 1024).unwrap();
        std::fs::write(&path, "different length after").unwrap();
        assert!(matches!(
            root.verify_import(&opened, &snapshot),
            Err(NotesError::SourceChanged)
        ));
    }
}

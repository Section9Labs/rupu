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
        for part in &components[..components.len() - 1] {
            dir = child(&dir, part.as_os_str(), false)?.ok_or(NotesError::NotFound)?;
        }
        let bytes = read_file(
            &dir,
            components.last().expect("nonempty").as_os_str(),
            limit,
        )?
        .ok_or(NotesError::NotFound)?;
        self.current()?;
        Ok(bytes)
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
    let fd = fs::openat(
        dir,
        ".lock",
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(io)?;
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
fn read_file(
    dir: &File,
    name: impl AsRef<std::ffi::OsStr>,
    max: usize,
) -> Result<Option<Vec<u8>>, NotesError> {
    let fd = match fs::openat(
        dir,
        name.as_ref(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    let mut file: File = fd.into();
    let before = fs::fstat(&file).map_err(io)?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1 {
        return Err(NotesError::Corrupt);
    }
    if before.st_size < 0 || before.st_size as u64 > max as u64 {
        return Err(NotesError::LimitExceeded(
            "stored or imported file bytes".into(),
        ));
    }
    let mut bytes = Vec::new();
    (&mut file).take(max as u64 + 1).read_to_end(&mut bytes)?;
    let after = fs::fstat(&file).map_err(io)?;
    if bytes.len() > max {
        return Err(NotesError::LimitExceeded(
            "stored or imported file bytes".into(),
        ));
    }
    if before.st_size != after.st_size
        || before.st_mtime != after.st_mtime
        || before.st_mtime_nsec != after.st_mtime_nsec
        || before.st_ctime != after.st_ctime
        || before.st_ctime_nsec != after.st_ctime_nsec
        || bytes.len() as i64 != after.st_size
    {
        return Err(NotesError::SourceChanged);
    }
    Ok(Some(bytes))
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

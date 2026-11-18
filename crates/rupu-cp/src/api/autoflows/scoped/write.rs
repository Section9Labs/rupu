//! Scoped definition replacement. Stage a unique exclusive regular file in an
//! anchored directory; never open the predictable legacy `<stem>.tmp` path.
use crate::error::{ApiError, ApiResult};
use std::path::Path;

#[cfg(unix)]
mod unix {
    use super::*;
    use rustix::fs::{AtFlags, Mode, OFlags};
    use std::{
        fs::{File, Permissions},
        io::{Read, Write},
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::Component,
    };

    fn invalid(error: impl std::fmt::Display) -> ApiError {
        ApiError::bad_request(format!("cannot safely save selected source: {error}"))
    }
    fn changed() -> ApiError {
        ApiError::conflict("selected source changed; reload before saving")
    }
    fn directory(path: &Path) -> ApiResult<File> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = File::from(rustix::fs::open("/", flags, Mode::empty()).map_err(invalid)?);
        for part in path.components() {
            match part {
                Component::RootDir => (),
                Component::Normal(name) => {
                    dir = File::from(
                        rustix::fs::openat(&dir, name, flags, Mode::empty()).map_err(invalid)?,
                    );
                }
                _ => return Err(invalid("noncanonical directory")),
            }
        }
        Ok(dir)
    }
    fn current(dir: &File, name: &std::ffi::OsStr, expected: &str) -> ApiResult<std::fs::Metadata> {
        let file = File::from(
            rustix::fs::openat(
                dir,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(invalid)?,
        );
        let metadata = file.metadata().map_err(invalid)?;
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            return Err(invalid("source is not a bounded regular file"));
        }
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(invalid)?;
        if bytes.len() > 1024 * 1024 {
            return Err(invalid("source exceeds 1 MiB"));
        }
        let raw = String::from_utf8(bytes).map_err(invalid)?;
        if rupu_autoflow::scoped::revision(&raw) != expected {
            return Err(changed());
        }
        Ok(metadata)
    }
    pub(super) async fn lock(root: &Path) -> ApiResult<File> {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let dir = directory(&root.canonicalize().map_err(invalid)?)?;
            let flags = OFlags::RDWR
                | OFlags::CREATE
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC;
            let file = File::from(
                rustix::fs::openat(
                    &dir,
                    ".workflow-definitions.lock",
                    flags,
                    Mode::from_raw_mode(0o600),
                )
                .map_err(invalid)?,
            );
            let metadata = file.metadata().map_err(invalid)?;
            if !metadata.is_file() {
                return Err(invalid("definition lock is not a regular file"));
            }
            fs2::FileExt::lock_exclusive(&file).map_err(invalid)?;
            let check = File::from(
                rustix::fs::openat(
                    &dir,
                    ".workflow-definitions.lock",
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(invalid)?,
            );
            let current = check.metadata().map_err(invalid)?;
            if !current.is_file()
                || (current.dev(), current.ino()) != (metadata.dev(), metadata.ino())
            {
                return Err(changed());
            }
            Ok(file)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    }
    pub(super) fn replace(root: &Path, path: &Path, expected: &str, raw: &[u8]) -> ApiResult<()> {
        if path.parent() != Some(root) || raw.len() > 1024 * 1024 {
            return Err(invalid("invalid selected source path or size"));
        }
        let name = path
            .file_name()
            .ok_or_else(|| invalid("missing source filename"))?;
        let canonical = root.canonicalize().map_err(invalid)?;
        let dir = directory(&canonical)?;
        let identity = dir.metadata().map_err(invalid)?;
        let old = current(&dir, name, expected)?;
        let temp = format!(".autoflow-save-{}.tmp", ulid::Ulid::new());
        let fd = rustix::fs::openat(
            &dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(invalid)?;
        let result = (|| {
            let mut staged = File::from(fd);
            staged
                .set_permissions(Permissions::from_mode(old.mode() & 0o777))
                .map_err(invalid)?;
            staged.write_all(raw).map_err(invalid)?;
            staged.sync_all().map_err(invalid)?;
            let fresh_dir = directory(&root.canonicalize().map_err(invalid)?)?;
            let fresh = fresh_dir.metadata().map_err(invalid)?;
            if (fresh.dev(), fresh.ino()) != (identity.dev(), identity.ino()) {
                return Err(changed());
            }
            current(&dir, name, expected)?;
            rustix::fs::renameat(&dir, temp.as_str(), &dir, name).map_err(invalid)?;
            dir.sync_all().map_err(|_| ApiError::internal("save outcome is unconfirmed after replacement; reload the source before another save"))?;
            Ok(())
        })();
        let _ = rustix::fs::unlinkat(&dir, temp.as_str(), AtFlags::empty());
        result
    }
}

pub(super) async fn lock(root: &Path) -> ApiResult<std::fs::File> {
    #[cfg(unix)]
    {
        unix::lock(root).await
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        Err(ApiError::not_available(
            "safe scoped source writes require a Unix host",
        ))
    }
}

pub(super) fn replace(root: &Path, path: &Path, expected: &str, raw: &[u8]) -> ApiResult<()> {
    #[cfg(unix)]
    {
        unix::replace(root, path, expected, raw)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, path, expected, raw);
        Err(ApiError::not_available(
            "safe scoped source writes require a Unix host",
        ))
    }
}

#[cfg(all(test, unix))]
mod tests;

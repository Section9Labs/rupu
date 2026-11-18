//! Create in an explicit layer without following descendant symlinks or
//! replacing an existing definition. Publication is an atomic no-clobber link.
use super::*;
use rustix::fs::{AtFlags, Mode, OFlags};
use std::{fs::File, io::Write, path::Component};

fn io_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request(format!(
        "unable to create definition in selected scope: {error}"
    ))
}

fn directory(path: &FsPath) -> ApiResult<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = File::from(rustix::fs::open("/", flags, Mode::empty()).map_err(io_error)?);
    for component in path.components() {
        match component {
            Component::RootDir => (),
            Component::Normal(name) => {
                dir = File::from(
                    rustix::fs::openat(&dir, name, flags, Mode::empty()).map_err(io_error)?,
                );
            }
            _ => {
                return Err(ApiError::bad_request(
                    "registered project root is not canonical",
                ))
            }
        }
    }
    Ok(dir)
}

fn child(dir: &File, name: &str) -> ApiResult<File> {
    match rustix::fs::mkdirat(dir, name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => (),
        Err(error) => return Err(io_error(error)),
    }
    rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(io_error)
}

fn publish(dir: &File, name: &str, bytes: &[u8]) -> ApiResult<()> {
    let temporary = format!(".create-{}", ulid::Ulid::new());
    let fd = rustix::fs::openat(
        dir,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io_error)?;
    let result = (|| {
        let mut file = File::from(fd);
        file.write_all(bytes).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        rustix::fs::linkat(dir, temporary.as_str(), dir, name, AtFlags::empty()).map_err(|error| {
            if error == rustix::io::Errno::EXIST {
                ApiError::conflict("agentiflow definition already exists in requested scope")
            } else {
                io_error(error)
            }
        })
    })();
    let _ = rustix::fs::unlinkat(dir, temporary.as_str(), AtFlags::empty());
    result
}

pub(super) fn create(s: &AppState, q: &DefQuery, name: &str, bytes: &[u8]) -> ApiResult<Resolved> {
    let (root, scope, scope_kind, scope_id) = match q.scope_kind {
        Some(ScopeKind::Project) => {
            let id = q
                .scope_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| ApiError::bad_request("project scope requires scope_id"))?;
            let ws = store(s)
                .list()
                .map_err(|e| ApiError::internal(e.to_string()))?
                .into_iter()
                .find(|w| w.id == id)
                .ok_or_else(|| ApiError::not_found("registered project not found"))?;
            let root = FsPath::new(&ws.path).canonicalize().map_err(io_error)?;
            if rupu_workspace::project_layer_dir(&s.global_dir, Some(&root)).is_none() {
                return Err(ApiError::bad_request(
                    "selected project has no separate project layer",
                ));
            }
            (root, scope_name(&ws), ScopeKind::Project, Some(ws.id))
        }
        None | Some(ScopeKind::Global) => {
            if q.scope_id.is_some() {
                return Err(ApiError::bad_request("scope_id requires project scope"));
            }
            if resolve(s, name).is_some() {
                return Err(ApiError::conflict("agentiflow definition already exists"));
            }
            (
                s.global_dir.canonicalize().map_err(io_error)?,
                "global".into(),
                ScopeKind::Global,
                None,
            )
        }
    };
    let root_fd = directory(&root)?;
    let (layer, parent) = if scope_kind == ScopeKind::Project {
        (root.join(".rupu"), child(&root_fd, ".rupu")?)
    } else {
        (root, root_fd)
    };
    let dir_fd = child(&parent, "agentiflows")?;
    let dir = layer.join("agentiflows");
    let filename = format!("{name}.yaml");
    publish(&dir_fd, &filename, bytes)?;
    Ok(Resolved {
        path: dir.join(filename),
        dir,
        scope,
        scope_kind,
        scope_id,
    })
}

#[cfg(test)]
mod tests;

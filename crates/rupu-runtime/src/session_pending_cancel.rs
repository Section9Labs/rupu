//! Exact pending-turn cancellation for managed drains.
//!
//! The managed journal lease serializes this rename with the worker's claim.
//! A cancellation tombstone is retained for the worker to project into its
//! session record. The caller never rewrites a session or signals a worker.
use crate::managed_work::{Context, OwnerStamp};
use anyhow::{ensure, Context as _};
use serde::Deserialize;
use std::{fs::File, io::Read, path::Path};

const MAX_QUEUE_ENTRIES: usize = 4096;
pub const MAX_TURN_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingCancelResult {
    Cancelled,
    AlreadyCancelled,
    AlreadyClaimed,
    /// No matching queue artifact was found. This is not terminal evidence.
    NotFound,
}

#[derive(Deserialize)]
struct Header {
    run_id: String,
    managed_owner: Option<OwnerStamp>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Read a bounded regular queue file through a no-follow directory descriptor.
/// Shared by dequeue and cancellation; FIFOs and symlinks never become requests.
#[cfg(unix)]
pub fn read_turn_bytes(queue: &Path, name: &std::ffi::OsStr) -> anyhow::Result<Vec<u8>> {
    use rustix::fs::{fstat, openat, FileType, Mode, OFlags};
    ensure!(
        Path::new(name).components().count() == 1,
        "invalid queue entry name"
    );
    // The session directory is trusted configuration (RUPU_HOME may be an
    // alias); the queue directory itself must not be a link.
    let dir = crate::retention_lease::open_directory_in_parent(queue)?;
    let fd = openat(
        &dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let stat = fstat(&fd).map_err(std::io::Error::from)?;
    ensure!(
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
            && stat.st_nlink == 1
            && stat.st_size >= 0
            && stat.st_size as u64 <= MAX_TURN_BYTES,
        "invalid or oversized session queue entry"
    );
    let mut bytes = Vec::new();
    File::from(fd)
        .take(MAX_TURN_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_TURN_BYTES,
        "session queue entry grew beyond limit"
    );
    Ok(bytes)
}

#[cfg(not(unix))]
pub fn read_turn_bytes(_queue: &Path, _name: &std::ffi::OsStr) -> anyhow::Result<Vec<u8>> {
    anyhow::bail!("managed pending cancellation requires Unix")
}

/// Cancel only the exact owned request if the worker has not claimed it.
/// Missing, malformed or mismatched provenance cannot authorize a cancellation.
#[cfg(unix)]
pub fn request(
    global: &Path,
    session_id: &str,
    run_id: &str,
    expected: &OwnerStamp,
) -> anyhow::Result<PendingCancelResult> {
    ensure!(
        valid_id(session_id) && valid_id(run_id),
        "invalid exact session or run ID"
    );
    ensure!(
        matches!(
            expected.kind.as_str(),
            "session_turn" | "session_compaction"
        ) && expected.target == format!("{session_id}/{run_id}"),
        "ownership does not address this session turn"
    );
    let context = Context::from_stamp(global, expected)?;
    let mut owner = context.lock_owner(expected)?;
    let queue = global
        .canonicalize()?
        .join("sessions")
        .join(session_id)
        .join("queue");
    let directory = match crate::retention_lease::open_directory(&queue) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PendingCancelResult::NotFound)
        }
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&queue)? {
        ensure!(
            names.len() < MAX_QUEUE_ENTRIES,
            "session queue exceeds drain inspection limit"
        );
        names.push(entry?.file_name());
    }
    names.sort();
    let mut matching = Vec::new();
    for name in names {
        let extension = Path::new(&name)
            .extension()
            .and_then(|value| value.to_str());
        if !matches!(extension, Some("json" | "processing" | "cancelled")) {
            continue;
        }
        let bytes = read_turn_bytes(&queue, &name)?;
        let header: Header =
            serde_json::from_slice(&bytes).context("parse session queue ownership")?;
        if header.run_id == run_id {
            ensure!(
                header.managed_owner.as_ref() == Some(expected),
                "queued turn ownership differs from reviewed owner"
            );
            matching.push(name);
        }
    }
    ensure!(
        matching.len() <= 1,
        "duplicate exact turn queue artifacts; cannot cancel safely"
    );
    let Some(name) = matching.pop() else {
        return Ok(PendingCancelResult::NotFound);
    };
    match Path::new(&name)
        .extension()
        .and_then(|value| value.to_str())
    {
        Some("processing") => Ok(PendingCancelResult::AlreadyClaimed),
        Some("cancelled") => {
            owner.terminal("cancelled_before_execution")?;
            Ok(PendingCancelResult::AlreadyCancelled)
        }
        Some("json") => {
            let cancelled = Path::new(&name).with_extension("cancelled");
            // Never overwrite existing cancellation evidence.
            ensure!(
                std::fs::symlink_metadata(queue.join(&cancelled))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                "cancellation destination already exists"
            );
            rustix::fs::renameat(&directory, &name, &directory, &cancelled)?;
            directory.sync_all()?;
            // If this write fails the tombstone still forbids execution; retry
            // reconciles it. Failure must not be reported as successful drain.
            owner.terminal("cancelled_before_execution")?;
            Ok(PendingCancelResult::Cancelled)
        }
        _ => unreachable!(),
    }
}

#[cfg(not(unix))]
pub fn request(
    _global: &Path,
    _session_id: &str,
    _run_id: &str,
    _expected: &OwnerStamp,
) -> anyhow::Result<PendingCancelResult> {
    anyhow::bail!("managed pending cancellation requires Unix")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink};

    fn fixture() -> (tempfile::TempDir, Context, OwnerStamp, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let context =
            Context::activate(root.path(), "352b0b5b-8851-4c1c-9c91-5c347bdc2f18").unwrap();
        let owner = context
            .begin("session_turn", "session_one/run_one")
            .unwrap();
        let stamp = owner.stamp().clone();
        let queue = root.path().join("sessions/session_one/queue");
        fs::create_dir_all(&queue).unwrap();
        fs::write(
            queue.join("request_one.json"),
            serde_json::to_vec(&json!({
                "run_id":"run_one", "managed_owner": stamp,
            }))
            .unwrap(),
        )
        .unwrap();
        drop(owner);
        (root, context, stamp, queue)
    }

    #[test]
    fn exact_pending_cancel_works_after_fence_and_is_idempotent() {
        let (root, context, stamp, queue) = fixture();
        context.fence().unwrap();
        assert_eq!(
            request(root.path(), "session_one", "run_one", &stamp).unwrap(),
            PendingCancelResult::Cancelled
        );
        assert!(!queue.join("request_one.json").exists());
        assert!(queue.join("request_one.cancelled").exists());
        assert_eq!(
            request(root.path(), "session_one", "run_one", &stamp).unwrap(),
            PendingCancelResult::AlreadyCancelled
        );
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }

    #[test]
    fn claimed_or_missing_turn_is_never_reported_cancelled() {
        let (root, context, stamp, queue) = fixture();
        fs::rename(
            queue.join("request_one.json"),
            queue.join("request_one.processing"),
        )
        .unwrap();
        assert_eq!(
            request(root.path(), "session_one", "run_one", &stamp).unwrap(),
            PendingCancelResult::AlreadyClaimed
        );
        fs::remove_file(queue.join("request_one.processing")).unwrap();
        assert_eq!(
            request(root.path(), "session_one", "run_one", &stamp).unwrap(),
            PendingCancelResult::NotFound
        );
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[test]
    fn another_turn_or_missing_owner_cannot_be_cancelled() {
        let (root, context, stamp, queue) = fixture();
        assert!(request(root.path(), "session_one", "run_two", &stamp).is_err());
        fs::write(queue.join("request_one.json"), br#"{"run_id":"run_one"}"#).unwrap();
        assert!(request(root.path(), "session_one", "run_one", &stamp).is_err());
        assert!(queue.join("request_one.json").exists());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[test]
    fn leased_claim_excludes_cancellation_without_consuming_request() {
        let (root, context, stamp, queue) = fixture();
        let held = context.lock_owner(&stamp).unwrap();
        let error = request(root.path(), "session_one", "run_one", &stamp).unwrap_err();
        assert!(error.chain().any(|cause| cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)));
        assert!(queue.join("request_one.json").exists());
        drop(held);
        assert_eq!(
            request(root.path(), "session_one", "run_one", &stamp).unwrap(),
            PendingCancelResult::Cancelled
        );
    }

    #[test]
    fn symlinked_queue_entry_is_refused_without_touching_target() {
        let (root, _, stamp, queue) = fixture();
        let outside = root.path().join("keep.json");
        fs::rename(queue.join("request_one.json"), &outside).unwrap();
        let original = fs::read(&outside).unwrap();
        symlink(&outside, queue.join("request_one.json")).unwrap();
        assert!(request(root.path(), "session_one", "run_one", &stamp).is_err());
        assert_eq!(fs::read(&outside).unwrap(), original);
    }

    #[test]
    fn duplicate_artifacts_and_traversal_are_refused() {
        let (root, _, stamp, queue) = fixture();
        fs::copy(queue.join("request_one.json"), queue.join("duplicate.json")).unwrap();
        assert!(request(root.path(), "session_one", "run_one", &stamp).is_err());
        assert!(request(root.path(), "../session_one", "run_one", &stamp).is_err());
        assert!(queue.join("request_one.json").exists());
    }
}

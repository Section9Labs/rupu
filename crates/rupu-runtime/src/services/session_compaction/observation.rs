//! Nonmutating presentation reads. This is never admission authority: commands
//! must continue using the locked compaction checks in the parent module.
use super::{Compaction, MARKER};
use serde::Serialize;
use std::{fs, io::Read, path::Path};

const MAX_MARKER_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStatus {
    Missing,
    Live,
    Stale,
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct Observation {
    pub status: ObservationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip)]
    pub marker: Option<Compaction>,
}

impl Observation {
    pub fn compacting(&self) -> Option<bool> {
        match self.status {
            ObservationStatus::Live => Some(true),
            ObservationStatus::Missing | ObservationStatus::Stale => Some(false),
            ObservationStatus::Unavailable => None,
        }
    }
    fn unavailable(reason: &'static str) -> Self {
        Self {
            status: ObservationStatus::Unavailable,
            reason: Some(reason),
            marker: None,
        }
    }
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev()
            && a.ino() == b.ino()
            && a.len() == b.len()
            && a.mtime() == b.mtime()
            && a.mtime_nsec() == b.mtime_nsec()
            && a.ctime() == b.ctime()
            && a.ctime_nsec() == b.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len()
            && a.modified().ok() == b.modified().ok()
            && a.created().ok() == b.created().ok()
    }
}

/// Observe one atomically published marker without creating a session lock,
/// taking a write lock, deleting stale bytes, or modifying the session. Unknown
/// state remains unknown. A concurrent replacement requires another observation.
pub fn observe(dir: &Path, alive: impl Fn(u32, Option<u64>) -> bool) -> Observation {
    let path = dir.join(MARKER);
    let before = match fs::symlink_metadata(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Observation {
                status: ObservationStatus::Missing,
                reason: None,
                marker: None,
            }
        }
        Err(_) => return Observation::unavailable("unreadable_marker"),
    };
    if !before.file_type().is_file() {
        return Observation::unavailable("not_regular_file");
    }
    if before.len() > MAX_MARKER_BYTES {
        return Observation::unavailable("marker_too_large");
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(_) => return Observation::unavailable("unreadable_marker"),
    };
    if !file
        .metadata()
        .is_ok_and(|opened| same_file(&before, &opened))
    {
        return Observation::unavailable("changed_marker");
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Observation::unavailable("unreadable_marker");
    }
    if bytes.len() as u64 > MAX_MARKER_BYTES {
        return Observation::unavailable("marker_too_large");
    }
    let marker: Compaction = match serde_json::from_slice(&bytes) {
        Ok(marker) => marker,
        Err(_) => return Observation::unavailable("malformed_marker"),
    };
    if marker.id.trim().is_empty()
        || marker.pid == 0
        || chrono::DateTime::parse_from_rfc3339(&marker.started_at).is_err()
    {
        return Observation::unavailable("malformed_marker");
    }
    let live = alive(marker.pid, marker.pid_start);
    if !fs::symlink_metadata(&path)
        .is_ok_and(|after| after.file_type().is_file() && same_file(&before, &after))
    {
        return Observation::unavailable("changed_marker");
    }
    Observation {
        status: if live {
            ObservationStatus::Live
        } else {
            ObservationStatus::Stale
        },
        reason: None,
        marker: Some(marker),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn marker() -> Compaction {
        Compaction {
            id: "cmp_observe".into(),
            pid: 41,
            pid_start: Some(19),
            started_at: "2026-11-18T00:00:00Z".into(),
        }
    }
    #[test]
    fn missing_observation_never_opens_an_existing_unusable_lock_or_creates_one() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            observe(temp.path(), |_, _| panic!("no process to observe")).status,
            ObservationStatus::Missing
        );
        assert!(!temp.path().join("session.lock").exists());
        fs::create_dir(temp.path().join("session.lock")).unwrap();
        assert_eq!(observe(temp.path(), |_, _| false).compacting(), Some(false));
    }
    #[test]
    fn live_and_stale_observation_preserve_exact_marker_and_pass_process_birth() {
        let temp = tempfile::tempdir().unwrap();
        let bytes = serde_json::to_vec(&marker()).unwrap();
        fs::write(temp.path().join(MARKER), &bytes).unwrap();
        for alive in [true, false] {
            let value = observe(temp.path(), |pid, birth| {
                assert_eq!((pid, birth), (41, Some(19)));
                alive
            });
            assert_eq!(value.compacting(), Some(alive));
            assert_eq!(value.marker, Some(marker()));
            assert_eq!(fs::read(temp.path().join(MARKER)).unwrap(), bytes);
            assert!(!temp.path().join("session.lock").exists());
        }
    }
    #[test]
    fn unreadable_malformed_and_oversized_markers_are_not_idle_and_are_not_removed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(MARKER);
        fs::write(&path, b"broken marker").unwrap();
        let value = observe(temp.path(), |_, _| panic!("malformed"));
        assert_eq!(value.compacting(), None);
        assert_eq!(value.reason, Some("malformed_marker"));
        assert_eq!(fs::read(&path).unwrap(), b"broken marker");
        fs::write(&path, vec![b'x'; MAX_MARKER_BYTES as usize + 1]).unwrap();
        assert_eq!(
            observe(temp.path(), |_, _| false).reason,
            Some("marker_too_large")
        );
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(
            observe(temp.path(), |_, _| false).reason,
            Some("not_regular_file")
        );
        assert!(path.is_dir());
    }
    #[test]
    fn concurrent_atomic_replacement_is_unknown_and_new_marker_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(MARKER);
        fs::write(&path, serde_json::to_vec(&marker()).unwrap()).unwrap();
        let mut replacement = marker();
        replacement.id = "cmp_replacement".into();
        let bytes = serde_json::to_vec(&replacement).unwrap();
        let value = observe(temp.path(), |_, _| {
            let next = temp.path().join("next.json");
            fs::write(&next, &bytes).unwrap();
            fs::rename(next, &path).unwrap();
            true
        });
        assert_eq!(value.compacting(), None);
        assert_eq!(value.reason, Some("changed_marker"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    #[cfg(unix)]
    #[test]
    fn symlink_marker_is_never_followed_or_changed() {
        let temp = tempfile::tempdir().unwrap();
        let external = temp.path().join("external");
        fs::write(&external, serde_json::to_vec(&marker()).unwrap()).unwrap();
        std::os::unix::fs::symlink(&external, temp.path().join(MARKER)).unwrap();
        assert_eq!(
            observe(temp.path(), |_, _| panic!("must not read target")).reason,
            Some("not_regular_file")
        );
        assert!(fs::symlink_metadata(temp.path().join(MARKER))
            .unwrap()
            .file_type()
            .is_symlink());
    }
}

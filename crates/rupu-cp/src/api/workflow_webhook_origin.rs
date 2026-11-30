//! Receiver-owned webhook evidence. Never derive authority from event JSON.
use crate::{error::ApiResult, state::AppState};
use rupu_orchestrator::{runs::RunRecord, webhook_origin::WebhookRunOrigin};
use rustix::fs::{Mode, OFlags};
use serde_json::{json, Value};
use std::os::unix::fs::MetadataExt;
use std::{
    fs::File,
    io::Read,
    path::{Component, Path},
};

pub(super) const FEATURE: &str = "workflow.webhook_origin.v1";
pub(super) const MAX_ORIGIN: usize = 16 * 1024;
pub(super) const MAX_SOURCE: usize = 1024 * 1024;
pub(super) const MAX_HISTORY_INPUT: usize = 8 * 1024 * 1024;

pub(super) fn unavailable() -> Value {
    json!({"state":"unavailable","reason":"webhook_origin_unverified"})
}

fn open_directory(path: &Path) -> std::io::Result<File> {
    let flags =
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let invalid =
        || std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid proof directory");
    if !path.is_absolute() {
        return Err(invalid());
    }
    let mut dir = rustix::fs::open("/", flags, Mode::empty())?;
    for part in path.components().filter(|part| *part != Component::RootDir) {
        let Component::Normal(part) = part else {
            return Err(invalid());
        };
        dir = rustix::fs::openat(&dir, part, flags, Mode::empty())?;
    }
    Ok(File::from(dir))
}
fn stamp(meta: &std::fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64, u64) {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.nlink(),
    )
}

pub(super) fn project(run: &RunRecord, sidecar: Option<&[u8]>, source: Option<&[u8]>) -> Value {
    let Some(sidecar) = sidecar else {
        return json!({"state":"missing"});
    };
    let origin = serde_json::from_slice::<WebhookRunOrigin>(sidecar).ok();
    let source = source.and_then(|s| std::str::from_utf8(s).ok());
    match origin.filter(|o| {
        source.is_some() && o.validate_for(&run.id, &run.workspace_id, &run.workflow_name, source)
    }) {
        Some(origin) => json!({"state":"available","value":origin}),
        None => unavailable(),
    }
}

/// Remove reserved fields from stored JSON before installing only checked evidence.
/// An event payload (or legacy unknown run.json field) never provides provenance.
pub(super) fn attach(run: &mut Value, evidence: &Value) {
    let Some(object) = run.as_object_mut() else {
        return;
    };
    object.remove("webhook_origin");
    object.remove("webhook_origin_state");
    object.remove("webhook_origin_reason");
    object.insert("webhook_origin_state".into(), evidence["state"].clone());
    if evidence["state"] == "available" {
        object.insert("webhook_origin".into(), evidence["value"].clone());
    } else if let Some(reason) = evidence.get("reason") {
        object.insert("webhook_origin_reason".into(), reason.clone());
    }
}

/// History only reads evidence for the already-scoped, selected page (<=100).
/// Delivery search is deliberately not inferred from this partial page.
pub(super) fn history(
    s: &AppState,
    run: &RunRecord,
    archived: bool,
    remaining: &mut usize,
) -> Value {
    let mut load = || -> ApiResult<Value> {
        super::runs::validate_id(&run.id)?;
        let mut components = Path::new(&run.id).components();
        if !matches!(components.next(), Some(Component::Normal(part)) if part == run.id.as_str())
            || components.next().is_some()
        {
            return Err(crate::error::ApiError::conflict(
                "invalid webhook owner basename",
            ));
        }
        let root = if archived {
            s.run_store.archive_root()
        } else {
            s.run_store.root.clone()
        };
        let root = root
            .canonicalize()
            .map_err(|_| crate::error::ApiError::conflict("run root unavailable"))?;
        let path = root.join(&run.id);
        let dir = open_directory(&path)
            .map_err(|_| crate::error::ApiError::conflict("webhook owner directory unavailable"))?;
        let placement = dir
            .metadata()
            .map_err(|_| crate::error::ApiError::conflict("webhook owner directory unavailable"))?;
        let check_placement = || -> ApiResult<()> {
            let current = open_directory(&path)
                .and_then(|file| file.metadata())
                .map_err(|_| crate::error::ApiError::conflict("webhook owner directory changed"))?;
            if current.dev() != placement.dev() || current.ino() != placement.ino() {
                return Err(crate::error::ApiError::conflict(
                    "webhook owner directory changed",
                ));
            }
            Ok(())
        };
        let mut read = |name: &str, cap: usize| -> ApiResult<Option<Vec<u8>>> {
            let cap = cap.min(*remaining);
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = match rustix::fs::openat(&dir, name, flags, Mode::empty()) {
                Ok(file) => File::from(file),
                Err(rustix::io::Errno::NOENT) => {
                    check_placement()?;
                    return Ok(None);
                }
                Err(_) => {
                    return Err(crate::error::ApiError::conflict(
                        "webhook origin artifact unavailable",
                    ))
                }
            };
            let before = file.metadata().map_err(|_| {
                crate::error::ApiError::conflict("webhook origin metadata unavailable")
            })?;
            if !before.is_file() || before.nlink() != 1 || before.len() > cap as u64 {
                return Err(crate::error::ApiError::conflict(
                    "webhook origin artifact oversized",
                ));
            }
            let mut bytes = Vec::new();
            let result = (&file).take(cap as u64 + 1).read_to_end(&mut bytes);
            *remaining = remaining.saturating_sub(bytes.len());
            result.map_err(|_| {
                crate::error::ApiError::conflict("webhook origin artifact unreadable")
            })?;
            let after = file.metadata().map_err(|_| {
                crate::error::ApiError::conflict("webhook origin metadata unavailable")
            })?;
            let reopened = rustix::fs::openat(&dir, name, flags, Mode::empty())
                .ok()
                .map(File::from)
                .and_then(|file| file.metadata().ok());
            let same = reopened
                .is_some_and(|current| current.is_file() && stamp(&current) == stamp(&before));
            check_placement()?;
            if bytes.len() > cap
                || bytes.len() as u64 != before.len()
                || stamp(&before) != stamp(&after)
                || !same
            {
                return Err(crate::error::ApiError::conflict(
                    "webhook origin artifact changed",
                ));
            }
            Ok(Some(bytes))
        };
        let Some(sidecar) = read("webhook_origin.json", MAX_ORIGIN)? else {
            return Ok(json!({"state":"missing"}));
        };
        let owner = read("run.json", 256 * 1024)?;
        let owner = owner
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<RunRecord>(bytes).ok());
        if !owner.is_some_and(|owner| {
            owner.id == run.id
                && owner.workspace_id == run.workspace_id
                && owner.workflow_name == run.workflow_name
                && owner.started_at == run.started_at
                && owner.workspace_path == run.workspace_path
                && owner.worker_id == run.worker_id
        }) {
            return Err(crate::error::ApiError::conflict("webhook owner changed"));
        }
        let source = read("workflow.yaml", MAX_SOURCE)?;
        Ok(project(run, Some(&sidecar), source.as_deref()))
    };
    load().unwrap_or_else(|_| unavailable())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    #[test]
    fn history_optional_proof_is_bounded_and_archive_qualified() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(
            tmp.path().canonicalize().unwrap(),
            rupu_config::PricingConfig::default(),
        );
        let run: RunRecord = serde_json::from_value(json!({"id":"run_origin","workflow_name":"review","status":"completed","inputs":{},"workspace_id":"ws_origin","workspace_path":"/fixture","transcript_dir":"/fixture/transcripts","started_at":"2026-11-09T10:00:00Z"})).unwrap();
        let source = "name: review\ntrigger:\n  on: event\n  event: issue.queue_entered\n  filter: '{{ true }}'\nsteps:\n  - id: review\n    agent: reviewer\n    prompt: Review\n";
        state.run_store.create(run.clone(), source).unwrap();
        let origin = json!({"schema_version":1,"source":"authenticated_webhook_receiver","receipt_id":"webhook_01J00000000000000000000000","received_at":"2026-11-09T09:59:59Z","vendor":"github","authentication":"hmac_sha256","delivery_id":"delivery-fixture","canonical_event_id":"github.issue.labeled","matched_event_id":"issue.queue_entered","trigger_pattern":"issue.queue_entered","filter_evaluated":true,"run_id":run.id,"workspace_id":run.workspace_id,"workflow_name":run.workflow_name,"workflow_fingerprint":format!("sha256:{:x}", Sha256::digest(source.as_bytes()))});
        assert_eq!(
            history(&state, &run, false, &mut { MAX_HISTORY_INPUT })["state"],
            "missing"
        );
        std::fs::write(
            state
                .run_store
                .root
                .join(&run.id)
                .join("webhook_origin.json"),
            origin.to_string(),
        )
        .unwrap();
        assert_eq!(
            history(&state, &run, false, &mut { MAX_HISTORY_INPUT })["value"],
            origin
        );
        assert_eq!(history(&state, &run, false, &mut 1)["state"], "unavailable");
        state.run_store.archive(&run.id).unwrap();
        assert_eq!(
            history(&state, &run, true, &mut { MAX_HISTORY_INPUT })["value"],
            origin
        );
        let mut foreign = run.clone();
        foreign.workspace_id = "ws_foreign".into();
        assert_eq!(
            history(&state, &foreign, true, &mut { MAX_HISTORY_INPUT })["state"],
            "unavailable"
        );
        let archived = state.run_store.archive_root().join(&run.id);
        std::fs::hard_link(
            archived.join("webhook_origin.json"),
            archived.join("origin-alias"),
        )
        .unwrap();
        assert_eq!(
            history(&state, &run, true, &mut { MAX_HISTORY_INPUT })["state"],
            "unavailable"
        );
        std::fs::remove_file(archived.join("origin-alias")).unwrap();
        let moved = state.run_store.archive_root().join("moved_run");
        std::fs::rename(&archived, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &archived).unwrap();
        assert_eq!(
            history(&state, &run, true, &mut { MAX_HISTORY_INPUT })["state"],
            "unavailable"
        );
    }
    #[test]
    fn history_rejects_imported_unsafe_ids_before_any_proof_read() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(
            tmp.path().canonicalize().unwrap(),
            rupu_config::PricingConfig::default(),
        );
        let mut run: RunRecord = serde_json::from_value(json!({"id":"run_origin","workflow_name":"review","status":"completed","inputs":{},"workspace_id":"ws_origin","workspace_path":"/fixture","transcript_dir":"/fixture/transcripts","started_at":"2026-11-09T10:00:00Z"})).unwrap();
        for id in [
            "/tmp/foreign",
            "../run_other",
            "nested/run_other",
            ".",
            "",
            "run\\other",
        ] {
            run.id = id.into();
            let mut remaining = MAX_HISTORY_INPUT;
            assert_eq!(
                history(&state, &run, false, &mut remaining)["state"],
                "unavailable",
                "{id}"
            );
            assert_eq!(remaining, MAX_HISTORY_INPUT);
        }
    }
}

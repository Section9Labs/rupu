//! A note-bearing creation is at most one starter invocation. The immutable
//! claim survives crashes; an uncertain claim is never automatically retried.
use crate::error::{ApiError, ApiResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

#[path = "project_session_receipt_disk.rs"]
mod disk;

#[derive(Debug)]
pub(super) struct Receipt {
    #[cfg(test)]
    path: PathBuf,
    name: String,
    disk: disk::Store,
    owned_claim: Mutex<Option<disk::Snapshot>>,
    global: PathBuf,
    project_binding: String,
    digest: String,
    project_id: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    #[serde(default)]
    project_binding: String,
    version: u32,
    digest: String,
    project_id: String,
}
impl Receipt {
    pub(super) fn new(global: &Path, project: &str, key: &str, body: &Value) -> ApiResult<Self> {
        if key.is_empty()
            || key.len() > 80
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(ApiError::bad_request(
                "creation_id must be an ASCII identifier of 1–80 characters",
            ));
        }
        // Include endpoint and project identity, not only the selected refs.
        let bytes = serde_json::to_vec(&("POST /api/projects/:id/sessions", project, body))
            .map_err(io_error)?;
        let project_binding = current_binding(global, project)?;
        Ok(Self {
            global: global.to_owned(),
            project_binding,
            name: format!("{key}.json"),
            disk: disk::Store::new(global).map_err(io_error)?,
            owned_claim: Mutex::new(None),
            #[cfg(test)]
            path: global
                .join("session-start-receipts")
                .join(format!("{key}.json")),
            digest: format!("{:x}", Sha256::digest(bytes)),
            project_id: project.to_owned(),
        })
    }
    pub(super) fn lookup(global: &Path, project: &str, key: &str) -> ApiResult<Value> {
        let receipt = Self::new(global, project, key, &Value::Null)?;
        let captured = receipt
            .disk
            .read(&receipt.name, 1024)
            .map_err(io_error)?
            .ok_or_else(|| {
                ApiError::not_found("No session creation receipt exists for this request")
            })?;
        let claim: Claim = serde_json::from_slice(&captured.bytes).map_err(io_error)?;
        if claim.version != 2
            || claim.project_id != project
            || claim.project_binding != receipt.project_binding
        {
            return Err(ApiError::conflict(
                "The project owner changed since session creation. This receipt cannot be recovered for the current project.",
            ));
        }
        let matching = Self {
            digest: claim.digest,
            ..receipt
        };
        matching.verify_owner()?;
        let response = matching.completed(&captured)?;
        matching.verify_owner()?;
        matching
            .disk
            .verify(&matching.name, &captured)
            .map_err(io_error)?;
        Ok(match response {
            Some(response) => serde_json::json!({"state":"completed", "response":response}),
            None => serde_json::json!({"state":"pending"}),
        })
    }
    fn verify_owner(&self) -> ApiResult<()> {
        if current_binding(&self.global, &self.project_id)? != self.project_binding {
            return Err(ApiError::conflict("The project owner changed since session creation. Check the original project before recovering this request."));
        }
        Ok(())
    }
    fn done_name(&self) -> String {
        self.name.replace(".json", ".done")
    }
    fn completed(&self, claim: &disk::Snapshot) -> ApiResult<Option<Value>> {
        let done = self.disk.read(&self.done_name(), 16384).map_err(io_error)?;
        let response = done
            .as_ref()
            .map(|captured| serde_json::from_slice(&captured.bytes).map_err(io_error))
            .transpose()?;
        self.verify_owner()?;
        self.disk.verify(&self.name, claim).map_err(io_error)?;
        if let Some(done) = done {
            self.disk
                .verify(&self.done_name(), &done)
                .map_err(io_error)?;
        }
        Ok(response)
    }

    pub(super) fn existing(&self) -> ApiResult<Option<Value>> {
        self.verify_owner()?;
        let Some(captured) = self.disk.read(&self.name, 1024).map_err(io_error)? else {
            return Ok(None);
        };
        let claim: Claim = serde_json::from_slice(&captured.bytes).map_err(io_error)?;
        if claim.version != 2
            || claim.digest != self.digest
            || claim.project_id != self.project_id
            || claim.project_binding != self.project_binding
        {
            return Err(ApiError::conflict(
                "creation_id already belongs to a different request",
            ));
        }
        let response = self.completed(&captured)?;
        self.verify_owner()?;
        self.disk.verify(&self.name, &captured).map_err(io_error)?;
        if response.is_some() {
            return Ok(response);
        }
        Err(ApiError::conflict("Session creation is pending or its outcome is uncertain. Check the sessions list; this request will not be launched again."))
    }
    pub(super) fn claim(&self) -> ApiResult<Option<Value>> {
        self.verify_owner()?;
        let bytes = serde_json::to_vec(&Claim {
            version: 2,
            project_binding: self.project_binding.clone(),
            digest: self.digest.clone(),
            project_id: self.project_id.clone(),
        })
        .map_err(io_error)?;
        let captured = match self.disk.publish(&self.name, &bytes, 1024) {
            Ok(captured) => captured,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // A vanished/replaced competing claim is uncertainty, never a
                // successful fresh claim with permission to invoke the starter.
                return self.existing()?.map(Some).ok_or_else(|| {
                    ApiError::conflict(
                        "Session creation claim changed; this request will not be launched again",
                    )
                });
            }
            Err(e) => return Err(io_error(e)),
        };
        self.verify_owner()?;
        self.disk.verify(&self.name, &captured).map_err(io_error)?;
        *self.owned_claim.lock().map_err(io_error)? = Some(captured);
        Ok(None)
    }
    pub(super) fn complete(&self, response: &Value) -> ApiResult<()> {
        self.verify_owner()?;
        let held = self.owned_claim.lock().map_err(io_error)?;
        let captured = held.as_ref().ok_or_else(|| {
            ApiError::conflict("Session creation claim is not owned by this request")
        })?;
        self.disk.verify(&self.name, captured).map_err(io_error)?;
        self.disk
            .publish(
                &self.done_name(),
                &serde_json::to_vec(response).map_err(io_error)?,
                16384,
            )
            .map_err(io_error)?;
        self.disk.verify(&self.name, captured).map_err(io_error)?;
        self.verify_owner()
    }
}
// Resolve only current project ownership. Note content/revisions deliberately
// are not read: an accepted receipt must survive later note edits.
fn current_binding(global: &Path, project: &str) -> ApiResult<String> {
    let registry = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    };
    let workspace = registry
        .load(project)
        .map_err(io_error)?
        .filter(|workspace| workspace.id == project)
        .ok_or_else(|| ApiError::conflict("The original session project is no longer available"))?;
    let store =
        rupu_project_notes::ProjectNotesStore::new(global, project, Path::new(&workspace.path))
            .map_err(|e| {
                ApiError::conflict(format!("The original session project is unavailable: {e}"))
            })?;
    Ok(store.project_binding().to_owned())
}
fn io_error(e: impl std::fmt::Display) -> ApiError {
    ApiError::internal(format!(
        "Session creation receipt could not be recorded: {e}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    fn fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(tmp.path().join("workspaces")).unwrap();
        for id in ["ws_one", "ws_two"] {
            let record = rupu_workspace::Workspace {
                id: id.into(),
                path: project.to_string_lossy().into_owned(),
                repo_remote: None,
                initial_branch: None,
                created_at: "2026-11-18T00:00:00Z".into(),
                last_run_at: None,
            };
            fs::write(
                tmp.path().join("workspaces").join(format!("{id}.toml")),
                toml::to_string(&record).unwrap(),
            )
            .unwrap();
        }
        tmp
    }
    #[test]
    fn durable_claim_never_relaunches_and_completed_receipt_survives_reopen() {
        let tmp = fixture();
        let body = json!({"prompt":"review"});
        let r = Receipt::new(tmp.path(), "ws_one", "launch_one", &body).unwrap();
        assert!(r.existing().unwrap().is_none());
        assert!(r.claim().unwrap().is_none());
        assert!(Receipt::new(tmp.path(), "ws_one", "launch_one", &body)
            .unwrap()
            .claim()
            .is_err());
        assert!(Receipt::new(tmp.path(), "ws_two", "launch_one", &body)
            .unwrap()
            .existing()
            .is_err());
        assert!(Receipt::new(
            tmp.path(),
            "ws_one",
            "launch_one",
            &json!({"prompt":"other"})
        )
        .unwrap()
        .existing()
        .is_err());
        let reply = json!({"session_id":"ses_one"});
        r.complete(&reply).unwrap();
        assert_eq!(
            Receipt::new(tmp.path(), "ws_one", "launch_one", &body)
                .unwrap()
                .claim()
                .unwrap(),
            Some(reply)
        );
    }
    #[test]
    fn rebind_invalidates_held_pending_claim_and_completed_lookup() {
        let tmp = fixture();
        let receipt = Receipt::new(tmp.path(), "ws_one", "owner_claim", &Value::Null).unwrap();
        assert!(receipt.claim().unwrap().is_none());
        let registry = rupu_workspace::WorkspaceStore {
            root: tmp.path().join("workspaces"),
        };
        let mut workspace = registry.load("ws_one").unwrap().unwrap();
        let replacement = tmp.path().join("replacement");
        fs::create_dir_all(&replacement).unwrap();
        workspace.path = replacement.to_string_lossy().into_owned();
        fs::write(
            registry.root.join("ws_one.toml"),
            toml::to_string(&workspace).unwrap(),
        )
        .unwrap();
        assert!(receipt.existing().is_err());
        assert!(receipt.claim().is_err());
        assert!(receipt
            .complete(&json!({"session_id":"old_session"}))
            .is_err());
        let error = Receipt::lookup(tmp.path(), "ws_one", "owner_claim").unwrap_err();
        assert_eq!(error.0, axum::http::StatusCode::CONFLICT);
        assert!(!receipt.path.with_extension("done").exists());
    }
    #[test]
    fn legacy_unbound_receipt_cannot_be_replayed_or_upgraded() {
        let tmp = fixture();
        let receipt = Receipt::new(tmp.path(), "ws_one", "legacy_claim", &Value::Null).unwrap();
        fs::create_dir_all(receipt.path.parent().unwrap()).unwrap();
        fs::write(
            &receipt.path,
            serde_json::to_vec(&json!({"version":1,"digest":receipt.digest,"project_id":"ws_one"}))
                .unwrap(),
        )
        .unwrap();
        fs::write(
            receipt.path.with_extension("done"),
            br#"{"session_id":"old_session"}"#,
        )
        .unwrap();
        assert!(receipt.existing().is_err());
        assert!(receipt.claim().is_err());
        assert!(Receipt::lookup(tmp.path(), "ws_one", "legacy_claim").is_err());
    }
    #[test]
    fn concurrent_same_request_claim_has_only_one_winner() {
        let tmp = fixture();
        let barrier = std::sync::Barrier::new(2);
        let wins = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        let receipt =
                            Receipt::new(tmp.path(), "ws_one", "concurrent", &Value::Null).unwrap();
                        barrier.wait();
                        matches!(receipt.claim(), Ok(None))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| usize::from(handle.join().unwrap()))
                .sum::<usize>()
        });
        assert_eq!(wins, 1);
    }
    #[test]
    fn replaced_claim_cannot_publish_a_completed_response() {
        let tmp = fixture();
        let receipt = Receipt::new(tmp.path(), "ws_one", "replaced", &Value::Null).unwrap();
        receipt.claim().unwrap();
        let bytes = fs::read(&receipt.path).unwrap();
        fs::rename(&receipt.path, receipt.path.with_extension("old")).unwrap();
        fs::write(&receipt.path, bytes).unwrap();
        assert!(receipt.complete(&json!({"session_id":"one"})).is_err());
        assert!(!receipt.path.with_extension("done").exists());
    }
    #[test]
    fn unsafe_completed_response_is_not_recovered_or_relaunched() {
        let tmp = fixture();
        let receipt = Receipt::new(tmp.path(), "ws_one", "unsafe_done", &Value::Null).unwrap();
        receipt.claim().unwrap();
        let target = tmp.path().join("external-response");
        fs::write(&target, br#"{"session_id":"one"}"#).unwrap();
        std::os::unix::fs::symlink(&target, receipt.path.with_extension("done")).unwrap();
        assert!(receipt.existing().is_err());
        assert!(receipt.claim().is_err());
        assert!(Receipt::lookup(tmp.path(), "ws_one", "unsafe_done").is_err());
        assert_eq!(fs::read(target).unwrap(), br#"{"session_id":"one"}"#);
    }
    #[test]
    fn completion_requires_this_requests_claim_and_cannot_overwrite() {
        let tmp = fixture();
        let receipt = Receipt::new(tmp.path(), "ws_one", "owned", &Value::Null).unwrap();
        assert!(receipt.complete(&json!({"session_id":"one"})).is_err());
        receipt.claim().unwrap();
        receipt.complete(&json!({"session_id":"one"})).unwrap();
        assert!(receipt.complete(&json!({"session_id":"two"})).is_err());
        let reopened = Receipt::lookup(tmp.path(), "ws_one", "owned").unwrap();
        assert_eq!(
            reopened,
            json!({"state":"completed","response":{"session_id":"one"}})
        );
    }
    #[test]
    fn failed_journal_and_unsafe_keys_refuse_before_launch() {
        let tmp = fixture();
        assert!(Receipt::new(tmp.path(), "ws_one", "../escape", &Value::Null).is_err());
        fs::write(tmp.path().join("session-start-receipts"), "not a directory").unwrap();
        assert!(Receipt::new(tmp.path(), "ws_one", "launch_one", &Value::Null).is_err());
    }
}

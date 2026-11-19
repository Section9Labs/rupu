//! A note-bearing creation is at most one starter invocation. The immutable
//! claim survives crashes; an uncertain claim is never automatically retried.
use crate::error::{ApiError, ApiResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub(super) struct Receipt {
    path: PathBuf,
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
            path: global
                .join("session-start-receipts")
                .join(format!("{key}.json")),
            digest: format!("{:x}", Sha256::digest(bytes)),
            project_id: project.to_owned(),
        })
    }
    pub(super) fn lookup(global: &Path, project: &str, key: &str) -> ApiResult<Value> {
        let receipt = Self::new(global, project, key, &Value::Null)?;
        let meta = fs::metadata(&receipt.path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ApiError::not_found("No session creation receipt exists for this request")
            } else {
                io_error(e)
            }
        })?;
        if !meta.is_file() || meta.len() > 1024 {
            return Err(ApiError::conflict(
                "Session creation receipt is unavailable",
            ));
        }
        let claim: Claim = serde_json::from_slice(&fs::read(&receipt.path).map_err(io_error)?)
            .map_err(io_error)?;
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
        let response = matching.completed()?;
        matching.verify_owner()?;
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
    fn completed(&self) -> ApiResult<Option<Value>> {
        let done = self.path.with_extension("done");
        match fs::metadata(&done) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error(e)),
            Ok(meta) if meta.is_file() && meta.len() <= 16384 => {
                serde_json::from_slice(&fs::read(done).map_err(io_error)?)
                    .map(Some)
                    .map_err(io_error)
            }
            Ok(_) => Err(ApiError::conflict(
                "Session creation receipt is unavailable",
            )),
        }
    }

    pub(super) fn existing(&self) -> ApiResult<Option<Value>> {
        self.verify_owner()?;
        match fs::metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(e)),
            Ok(meta) if !meta.is_file() || meta.len() > 1024 => {
                return Err(ApiError::conflict(
                    "creation receipt is unavailable; do not retry this launch",
                ))
            }
            Ok(_) => {}
        }
        let claim: Claim =
            serde_json::from_slice(&fs::read(&self.path).map_err(io_error)?).map_err(io_error)?;
        if claim.version != 2
            || claim.digest != self.digest
            || claim.project_id != self.project_id
            || claim.project_binding != self.project_binding
        {
            return Err(ApiError::conflict(
                "creation_id already belongs to a different request",
            ));
        }
        let response = self.completed()?;
        self.verify_owner()?;
        if response.is_some() {
            return Ok(response);
        }
        Err(ApiError::conflict("Session creation is pending or its outcome is uncertain. Check the sessions list; this request will not be launched again."))
    }
    pub(super) fn claim(&self) -> ApiResult<Option<Value>> {
        self.verify_owner()?;
        let dir = self.path.parent().expect("receipt parent");
        fs::create_dir_all(dir).map_err(io_error)?;
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return self.existing(),
            Err(e) => return Err(io_error(e)),
        };
        let bytes = serde_json::to_vec(&Claim {
            version: 2,
            project_binding: self.project_binding.clone(),
            digest: self.digest.clone(),
            project_id: self.project_id.clone(),
        })
        .map_err(io_error)?;
        file.write_all(&bytes).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
        self.verify_owner()?;
        Ok(None)
    }
    pub(super) fn complete(&self, response: &Value) -> ApiResult<()> {
        self.verify_owner()?;
        let parent = self.path.parent().expect("receipt parent");
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
        tmp.write_all(&serde_json::to_vec(response).map_err(io_error)?)
            .map_err(io_error)?;
        tmp.as_file().sync_all().map_err(io_error)?;
        tmp.persist_noclobber(self.path.with_extension("done"))
            .map_err(io_error)?;
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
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
    fn failed_journal_and_unsafe_keys_refuse_before_launch() {
        let tmp = fixture();
        assert!(Receipt::new(tmp.path(), "ws_one", "../escape", &Value::Null).is_err());
        fs::write(tmp.path().join("session-start-receipts"), "not a directory").unwrap();
        assert!(
            Receipt::new(tmp.path(), "ws_one", "launch_one", &Value::Null)
                .unwrap()
                .claim()
                .is_err()
        );
    }
}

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
    digest: String,
    project_id: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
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
        Ok(Self {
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
        if claim.version != 1 || claim.project_id != project {
            return Err(ApiError::not_found(
                "No session creation receipt exists for this project",
            ));
        }
        let matching = Self {
            digest: claim.digest,
            ..receipt
        };
        match matching.existing() {
            Ok(Some(response)) => Ok(serde_json::json!({"state":"completed", "response":response})),
            Err(ApiError(status, _)) if status == axum::http::StatusCode::CONFLICT => {
                Ok(serde_json::json!({"state":"pending"}))
            }
            Ok(None) => Err(ApiError::not_found(
                "No session creation receipt exists for this request",
            )),
            Err(error) => Err(error),
        }
    }
    pub(super) fn existing(&self) -> ApiResult<Option<Value>> {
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
        if claim.version != 1 || claim.digest != self.digest || claim.project_id != self.project_id
        {
            return Err(ApiError::conflict(
                "creation_id already belongs to a different request",
            ));
        }
        let done = self.path.with_extension("done");
        if let Ok(meta) = fs::metadata(&done) {
            if meta.is_file() && meta.len() <= 16384 {
                return serde_json::from_slice(&fs::read(done).map_err(io_error)?)
                    .map(Some)
                    .map_err(io_error);
            }
        }
        Err(ApiError::conflict("Session creation is pending or its outcome is uncertain. Check the sessions list; this request will not be launched again."))
    }
    pub(super) fn claim(&self) -> ApiResult<Option<Value>> {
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
            version: 1,
            digest: self.digest.clone(),
            project_id: self.project_id.clone(),
        })
        .map_err(io_error)?;
        file.write_all(&bytes).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
        Ok(None)
    }
    pub(super) fn complete(&self, response: &Value) -> ApiResult<()> {
        let parent = self.path.parent().expect("receipt parent");
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
        tmp.write_all(&serde_json::to_vec(response).map_err(io_error)?)
            .map_err(io_error)?;
        tmp.as_file().sync_all().map_err(io_error)?;
        tmp.persist_noclobber(self.path.with_extension("done"))
            .map_err(io_error)?;
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)
    }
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
    #[test]
    fn durable_claim_never_relaunches_and_completed_receipt_survives_reopen() {
        let tmp = tempfile::tempdir().unwrap();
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
    fn concurrent_same_request_claim_has_only_one_winner() {
        let tmp = tempfile::tempdir().unwrap();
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
        let tmp = tempfile::tempdir().unwrap();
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

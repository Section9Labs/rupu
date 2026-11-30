//! Receiver-authored evidence, separate from untrusted event payloads.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookVendor {
    Github,
    Gitlab,
    Linear,
    Jira,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookAuthentication {
    HmacSha256,
    SharedToken,
}

/// Local receiver evidence. Not an authorization token, replay-prevention
/// receipt, or proof that a provider authenticated its transport headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookRunOrigin {
    pub schema_version: u32,
    pub source: String,
    pub receipt_id: String,
    pub received_at: DateTime<Utc>,
    pub vendor: WebhookVendor,
    pub authentication: WebhookAuthentication,
    /// Observed header only; never taken from vendor JSON. Correlation only.
    pub delivery_id: Option<String>,
    pub canonical_event_id: String,
    pub matched_event_id: String,
    pub trigger_pattern: String,
    pub filter_evaluated: bool,
    pub run_id: String,
    pub workspace_id: String,
    pub workflow_name: String,
    pub workflow_fingerprint: String,
}

pub fn workflow_fingerprint(source: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(source.as_bytes()))
}

impl WebhookRunOrigin {
    pub const FILE_NAME: &'static str = "webhook_origin.json";
    pub const MAX_BYTES: usize = 16 * 1024;

    pub fn validate_for(
        &self,
        run_id: &str,
        workspace_id: &str,
        workflow_name: &str,
        workflow_yaml: Option<&str>,
    ) -> bool {
        self.schema_version == 1
            && self.source == "authenticated_webhook_receiver"
            && self.run_id == run_id
            && self.workspace_id == workspace_id
            && self.workflow_name == workflow_name
            && self
                .receipt_id
                .strip_prefix("webhook_")
                .is_some_and(|id| id.parse::<ulid::Ulid>().is_ok())
            && self.delivery_id.as_ref().is_none_or(|id| {
                !id.is_empty() && id.len() <= 256 && id.bytes().all(|b| b.is_ascii_graphic())
            })
            && [
                &self.canonical_event_id,
                &self.matched_event_id,
                &self.trigger_pattern,
            ]
            .iter()
            .all(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
            && self.canonical_event_id.starts_with(match self.vendor {
                WebhookVendor::Github => "github.",
                WebhookVendor::Gitlab => "gitlab.",
                WebhookVendor::Linear => "linear.",
                WebhookVendor::Jira => "jira.",
            })
            && crate::event_matches(&self.trigger_pattern, &self.matched_event_id)
            && matches!(
                (&self.vendor, &self.authentication),
                (WebhookVendor::Gitlab, WebhookAuthentication::SharedToken)
                    | (
                        WebhookVendor::Github | WebhookVendor::Linear | WebhookVendor::Jira,
                        WebhookAuthentication::HmacSha256
                    )
            )
            && workflow_yaml.is_some_and(|yaml| {
                workflow_fingerprint(yaml) == self.workflow_fingerprint
                    && crate::Workflow::parse(yaml).is_ok_and(|wf| {
                        wf.name == self.workflow_name
                            && wf.trigger.on == crate::TriggerKind::Event
                            && wf.trigger.event.as_deref() == Some(&self.trigger_pattern)
                            && wf.trigger.filter.is_some() == self.filter_evaluated
                    })
            })
    }

    /// New run directory only. Failure stops launch. File and directory are
    /// synced before execution; never overwrite a previous dispatch's evidence.
    pub fn persist_new(&self, run_dir: &Path, workflow_yaml: &str) -> std::io::Result<()> {
        if !self.validate_for(
            &self.run_id,
            &self.workspace_id,
            &self.workflow_name,
            Some(workflow_yaml),
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid webhook origin",
            ));
        }
        let body = serde_json::to_vec(self)?;
        if body.len() > Self::MAX_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "webhook origin too large",
            ));
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(run_dir.join(Self::FILE_NAME))?;
        file.write_all(&body)?;
        file.sync_all()?;
        std::fs::File::open(run_dir)?.sync_all()?;
        // The run directory itself is new: persist its parent entry too.
        if let Some(parent) = run_dir.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const YAML: &str = "name: proof\ntrigger:\n  on: event\n  event: github.issue.*\nsteps:\n  - id: gate\n    agent: reviewer\n    prompt: Review\n";
    fn origin() -> WebhookRunOrigin {
        WebhookRunOrigin {
            schema_version: 1,
            source: "authenticated_webhook_receiver".into(),
            receipt_id: format!("webhook_{}", ulid::Ulid::new()),
            received_at: Utc::now(),
            vendor: WebhookVendor::Github,
            authentication: WebhookAuthentication::HmacSha256,
            delivery_id: Some("delivery-test".into()),
            canonical_event_id: "github.issue.created".into(),
            matched_event_id: "github.issue.created".into(),
            trigger_pattern: "github.issue.*".into(),
            filter_evaluated: false,
            run_id: "run_test".into(),
            workspace_id: "ws_test".into(),
            workflow_name: "proof".into(),
            workflow_fingerprint: workflow_fingerprint(YAML),
        }
    }
    #[test]
    fn durable_origin_is_exact_owner_snapshot_bound_and_cannot_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let value = origin();
        value.persist_new(dir.path(), YAML).unwrap();
        let loaded: WebhookRunOrigin = serde_json::from_slice(
            &std::fs::read(dir.path().join(WebhookRunOrigin::FILE_NAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(loaded, value);
        assert!(loaded.validate_for("run_test", "ws_test", "proof", Some(YAML)));
        for (run, ws, name, yaml) in [
            ("run_other", "ws_test", "proof", Some(YAML)),
            ("run_test", "ws_other", "proof", Some(YAML)),
            ("run_test", "ws_test", "other", Some(YAML)),
            ("run_test", "ws_test", "proof", None),
            ("run_test", "ws_test", "proof", Some("name: changed")),
        ] {
            assert!(!loaded.validate_for(run, ws, name, yaml));
        }
        assert_eq!(
            value.persist_new(dir.path(), YAML).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
    }
    #[test]
    fn malformed_or_inconsistent_origin_cannot_be_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let mut value = origin();
        value.authentication = WebhookAuthentication::SharedToken;
        assert!(value.persist_new(dir.path(), YAML).is_err());
        assert!(!dir.path().join(WebhookRunOrigin::FILE_NAME).exists());
        value = origin();
        value.delivery_id = Some("x\nsecret".into());
        assert!(value.persist_new(dir.path(), YAML).is_err());
        value = origin();
        value.trigger_pattern = "github.pr.*".into();
        assert!(value.persist_new(dir.path(), YAML).is_err());
        value = origin();
        value.canonical_event_id = "gitlab.issue.opened".into();
        assert!(value.persist_new(dir.path(), YAML).is_err());
        value = origin();
        value.matched_event_id = "github.pr.opened".into();
        assert!(value.persist_new(dir.path(), YAML).is_err());
        value = origin();
        value.filter_evaluated = true;
        assert!(value.persist_new(dir.path(), YAML).is_err());
    }
    #[test]
    fn persistence_failure_is_visible_and_does_not_reuse_another_record() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(WebhookRunOrigin::FILE_NAME)).unwrap();
        assert!(origin().persist_new(dir.path(), YAML).is_err());
    }
}

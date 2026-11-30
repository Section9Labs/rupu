//! Capability minted only by the authenticated HTTP handler. No Deserialize:
//! payload JSON, public dispatch_event and manual launch cannot supply it.
use rupu_orchestrator::webhook_origin::{
    workflow_fingerprint, WebhookAuthentication, WebhookRunOrigin, WebhookVendor,
};
use rupu_orchestrator::{Trigger, Workflow};

#[derive(Debug, Clone)]
pub(crate) struct VerifiedDelivery {
    receipt_id: String,
    received_at: chrono::DateTime<chrono::Utc>,
    vendor: WebhookVendor,
    delivery_id: Option<String>,
}
impl VerifiedDelivery {
    pub(crate) fn new(vendor: WebhookVendor, delivery_id: Option<&str>) -> Self {
        Self {
            receipt_id: format!("webhook_{}", ulid::Ulid::new()),
            received_at: chrono::Utc::now(),
            vendor,
            delivery_id: delivery_id
                .filter(|id| {
                    !id.is_empty() && id.len() <= 256 && id.bytes().all(|b| b.is_ascii_graphic())
                })
                .map(str::to_owned),
        }
    }
    pub(crate) fn matched(
        &self,
        canonical: &str,
        matched: &str,
        workflow: &Workflow,
    ) -> VerifiedWebhookMatch {
        VerifiedWebhookMatch {
            delivery: self.clone(),
            canonical: canonical.to_owned(),
            matched: matched.to_owned(),
            workflow_name: workflow.name.clone(),
            trigger: workflow.trigger.clone(),
            selected_workflow: serde_json::to_value(workflow).expect("serializable workflow"),
        }
    }
}
#[derive(Debug, Clone)]
pub struct VerifiedWebhookMatch {
    delivery: VerifiedDelivery,
    canonical: String,
    matched: String,
    workflow_name: String,
    trigger: Trigger,
    selected_workflow: serde_json::Value,
}
impl VerifiedWebhookMatch {
    /// Recheck the actual loaded rule before launch. A changed rule requires a
    /// new delivery; never claim it matched the earlier payload evaluation.
    /// The loader supplies a parsed definition, so formatting-only YAML changes
    /// remain equivalent; the persisted fingerprint binds the executed bytes.
    pub fn bind(
        &self,
        run_id: &str,
        workspace_id: &str,
        yaml: &str,
    ) -> anyhow::Result<WebhookRunOrigin> {
        let wf = Workflow::parse(yaml)?;
        anyhow::ensure!(
            wf.name == self.workflow_name
                && wf.trigger == self.trigger
                && serde_json::to_value(&wf)? == self.selected_workflow,
            "webhook definition changed before launch"
        );
        let origin = WebhookRunOrigin {
            schema_version: 1,
            source: "authenticated_webhook_receiver".into(),
            receipt_id: self.delivery.receipt_id.clone(),
            received_at: self.delivery.received_at,
            vendor: self.delivery.vendor.clone(),
            authentication: if self.delivery.vendor == WebhookVendor::Gitlab {
                WebhookAuthentication::SharedToken
            } else {
                WebhookAuthentication::HmacSha256
            },
            delivery_id: self.delivery.delivery_id.clone(),
            canonical_event_id: self.canonical.clone(),
            matched_event_id: self.matched.clone(),
            trigger_pattern: self.trigger.event.clone().unwrap_or_default(),
            filter_evaluated: self.trigger.filter.is_some(),
            run_id: run_id.to_owned(),
            workspace_id: workspace_id.to_owned(),
            workflow_name: wf.name,
            workflow_fingerprint: workflow_fingerprint(yaml),
        };
        anyhow::ensure!(
            origin.validate_for(run_id, workspace_id, &origin.workflow_name, Some(yaml)),
            "invalid webhook origin"
        );
        Ok(origin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const YAML: &str = "name: proof\ntrigger:\n  on: event\n  event: github.issue.*\n  filter: '{{ event.issue.number == 42 }}'\nsteps:\n  - id: gate\n    agent: reviewer\n    prompt: Review\n";
    #[test]
    fn receipt_is_local_and_header_is_bounded_correlation_only() {
        let wf = Workflow::parse(YAML).unwrap();
        let delivery = VerifiedDelivery::new(WebhookVendor::Github, Some("delivery-42"));
        let matched = delivery.matched("github.issue.created", "github.issue.created", &wf);
        let origin = matched.bind("run_real", "ws_real", YAML).unwrap();
        assert_eq!(origin.delivery_id.as_deref(), Some("delivery-42"));
        assert!(origin.receipt_id.starts_with("webhook_"));
        assert!(origin.filter_evaluated);
        assert_eq!(origin.trigger_pattern, "github.issue.*");
        assert!(matched
            .bind("run_real", "ws_real", &YAML.replace("== 42", "== 7"))
            .is_err());
        assert!(matched
            .bind(
                "run_real",
                "ws_real",
                &YAML.replace("name: proof", "name: other")
            )
            .is_err());
        assert!(matched
            .bind(
                "run_real",
                "ws_real",
                &YAML.replace("prompt: Review", "prompt: Changed")
            )
            .is_err());
        for bad in ["", "spaces here", "new\nline", &"x".repeat(257)] {
            assert!(VerifiedDelivery::new(WebhookVendor::Github, Some(bad))
                .delivery_id
                .is_none());
        }
        assert_ne!(
            VerifiedDelivery::new(WebhookVendor::Github, None).receipt_id,
            delivery.receipt_id
        );
    }
}

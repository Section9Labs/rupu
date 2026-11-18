//! `rupu cp serve` adapter for rupu-cp's `DefinitionGenerator` port. Calls
//! the orchestrator generation core with the real credential resolver and
//! gathers available agent names for workflow generation.

use std::path::PathBuf;

use rupu_auth::CredentialResolver as _;
use rupu_cp::definition_generator::{
    DefKind, DefinitionGenerator, GenDefError, GenerateDefRequest, GeneratedDef, ProviderModels,
};

pub struct RuntimeDefinitionGenerator {
    pub global_dir: PathBuf,
}

impl RuntimeDefinitionGenerator {
    /// A workflow request names the global layer's agents and skills; the CP
    /// has no project layer here.
    fn gen_request(
        &self,
        kind: DefKind,
        description: String,
        provider: String,
        model: String,
    ) -> rupu_orchestrator::GenerateRequest {
        match kind {
            DefKind::Agent => rupu_orchestrator::GenerateRequest {
                kind: rupu_orchestrator::GenKind::Agent,
                description,
                provider,
                model,
                available_agents: vec![],
                available_skills: vec![],
            },
            DefKind::Workflow => crate::cmd::workflow::workflow_gen_request(
                &self.global_dir,
                None,
                description,
                provider,
                model,
            ),
        }
    }
}

#[async_trait::async_trait]
impl DefinitionGenerator for RuntimeDefinitionGenerator {
    fn supports_managed_admission(&self) -> bool {
        true
    }

    async fn generate(&self, req: GenerateDefRequest) -> Result<GeneratedDef, GenDefError> {
        // Admission precedes credential resolution and provider setup. Keep
        // typed generation errors while the journal records execution return.
        crate::managed_producer::run_cancellable("definition_generation", async {
            Ok(self.generate_inner(req).await)
        })
        .await
        .map_err(|error| GenDefError::Failed(error.to_string()))?
    }

    async fn available_models(&self) -> Vec<ProviderModels> {
        self.available_models_inner().await
    }
}

impl RuntimeDefinitionGenerator {
    async fn generate_inner(&self, req: GenerateDefRequest) -> Result<GeneratedDef, GenDefError> {
        // Loaded here (rather than at its previous spot, right before
        // `gen_provider_config` below) so the SAME config also builds the
        // resolver: a declared account's SSO credential must be reachable
        // from the CP's "generate a definition" button too.
        let gen_cfg = rupu_config::layer_files_locked(rupu_config::LayerPaths::global_only(
            &self.global_dir.join("config.toml"),
        ))
        .unwrap_or_default();
        let resolver = crate::accounts::resolver_for(&gen_cfg);
        let (provider, model) = match (req.provider, req.model) {
            (Some(p), Some(m)) => (p, m),
            (Some(p), None) => {
                let m = rupu_orchestrator::generate::DEFAULT_GEN_MODELS
                    .iter()
                    .find(|(name, _)| *name == p)
                    .map(|(_, m)| m.to_string())
                    .ok_or_else(|| GenDefError::Failed(format!("unknown provider `{p}`")))?;
                (p, m)
            }
            (None, Some(m)) => {
                return Err(GenDefError::Failed(format!(
                    "model `{m}` requires a provider to be set"
                )))
            }
            (None, None) => rupu_orchestrator::pick_default_gen_model(&resolver)
                .await
                .ok_or(GenDefError::NoCredentials)?,
        };
        let gen_req = self.gen_request(req.kind, req.description, provider, model);
        // ISSUES.md I-74: honor `[providers.<name>]` here too. This path is
        // the CP's "generate a definition" button, so it previously ran with
        // none of the operator's timeout/retry/concurrency/base_url settings.
        // (`gen_cfg` was loaded above, alongside the resolver.)
        let gen_provider_config = rupu_runtime::provider_factory::ProviderConfig::for_agent(
            &gen_req.provider,
            &gen_cfg.providers,
            Default::default(),
            Some(gen_cfg.recovery.server_side_fallback),
        );
        let out = rupu_orchestrator::generate_definition(&gen_req, &resolver, &gen_provider_config)
            .await
            .map_err(|e| match e {
                rupu_orchestrator::GenerateError::NoCredentials => GenDefError::NoCredentials,
                other => GenDefError::Failed(other.to_string()),
            })?;
        Ok(GeneratedDef {
            raw: out.content,
            provider: out.provider,
            model: out.model,
            attempts: out.attempts,
        })
    }

    async fn available_models_inner(&self) -> Vec<ProviderModels> {
        // Mirrors `generate` above: build the resolver from this same
        // config so a declared account's SSO credential (not just the
        // bare `DEFAULT_GEN_MODELS` vendor names) is reflected here too.
        let gen_cfg = rupu_config::layer_files_locked(rupu_config::LayerPaths::global_only(
            &self.global_dir.join("config.toml"),
        ))
        .unwrap_or_default();
        let resolver = crate::accounts::resolver_for(&gen_cfg);
        let default = rupu_orchestrator::pick_default_gen_model(&resolver).await;
        let mut out = Vec::new();
        for &(provider, model) in rupu_orchestrator::generate::DEFAULT_GEN_MODELS {
            if resolver.get(provider, None).await.is_ok() {
                out.push(ProviderModels {
                    provider: provider.to_string(),
                    models: vec![model.to_string()],
                    is_default: default
                        .as_ref()
                        .map(|(p, _)| p == provider)
                        .unwrap_or(false),
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ENV_LOCK;

    #[test]
    fn a_workflow_request_carries_the_installed_skills() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("skills/pdf")).unwrap();
        let adapter = RuntimeDefinitionGenerator {
            global_dir: tmp.path().to_path_buf(),
        };
        let req = |kind| adapter.gen_request(kind, "d".into(), "p".into(), "m".into());
        assert_eq!(req(DefKind::Workflow).available_skills, ["pdf"]);
        assert!(req(DefKind::Agent).available_skills.is_empty());
    }

    #[tokio::test]
    async fn fenced_generation_is_refused_before_provider_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let context = rupu_runtime::managed_work::Context::activate(
            tmp.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        context.fence().unwrap();
        let adapter = RuntimeDefinitionGenerator {
            global_dir: context.global_dir.clone(),
        };
        let result = rupu_runtime::managed_work::scope(
            Some(context.clone()),
            adapter.generate(GenerateDefRequest {
                kind: DefKind::Agent,
                description: "never sent".into(),
                provider: None,
                model: None,
            }),
        )
        .await;
        assert!(
            matches!(result, Err(GenDefError::Failed(message)) if message.contains("admission is closed"))
        );
        assert_eq!(context.snapshot(10).unwrap().terminal_count, 0);
    }

    const VALID_AGENT_MD: &str = "---\nname: a\ndescription: d\nprovider: anthropic\nmodel: claude-sonnet-4-6\n---\n\nbody\n";

    #[tokio::test]
    async fn adapter_generates_agent_via_mock() {
        let _g = ENV_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let script = serde_json::json!([
            { "AssistantText": { "text": VALID_AGENT_MD, "stop": "end_turn" } }
        ])
        .to_string();
        std::env::set_var("RUPU_MOCK_PROVIDER_SCRIPT", &script);

        let adapter = RuntimeDefinitionGenerator {
            global_dir: tmp.path().to_path_buf(),
        };
        let context = rupu_runtime::managed_work::Context::activate(
            tmp.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        let out = rupu_runtime::managed_work::scope(
            Some(context.clone()),
            adapter.generate(GenerateDefRequest {
                kind: DefKind::Agent,
                description: "x".into(),
                provider: Some("anthropic".into()),
                model: Some("claude-sonnet-4-6".into()),
            }),
        )
        .await
        .expect("ok");
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        assert!(out.raw.contains("name: a"));
        let snapshot = context.snapshot(10).unwrap();
        assert_eq!(snapshot.total_unresolved, 0);
        assert_eq!(snapshot.terminal_count, 1);
    }
}

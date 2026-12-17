//! rupu-config — TOML-backed configuration with global+customer+project layering.
//!
//! Three-tier configuration: global (`~/.rupu/config.toml`), customer
//! (`~/.rupu/customers/<slug>/config.toml`), project
//! (`<repo>/.rupu/config.toml`). Each deep-merges into the one below it
//! (higher wins on conflict; arrays REPLACE lower layers so users can
//! subtract). See [`layer::layer_files`] for the
//! merge rules.

pub mod autoflow_config;
pub mod compaction_config;
pub mod config;
pub mod coverage_config;

// `layer_files` is implemented in Task 8 (TDD); the module exists here so
// that the lib re-export shape is stable from skeleton onward.
pub mod layer;
pub mod mcp;

pub mod findings_config;

pub mod netflow_config;

pub mod policy_config;

pub mod pricing;

pub mod pricing_config;

pub mod recovery_config;
pub mod resolve;
pub mod runtime_config;

pub mod provider_config;

pub mod scm_config;
pub mod storage_config;

pub mod triggers_config;

pub mod update_config;

pub use autoflow_config::{AutoflowCheckout, AutoflowConfig};
pub use compaction_config::CompactionConfig;
pub use config::{BashConfig, Config, UiConfig, UiCpConfig, UiPaletteConfig, UiSyntaxConfig};
pub use coverage_config::CoverageConfig;
pub use findings_config::FindingsConfig;
pub use layer::{layer_files, layer_files_locked, LayerError, LayerPaths};
pub use netflow_config::NetflowConfig;
pub use policy_config::{AgentiflowConfig, CpConfig, PolicyConfig};
pub use pricing_config::{
    CallTokens, LongContextTier, ModelPricing, PriceTier, PricedCost, PricingConfig, TieredBucket,
};
pub use provider_config::{CustomModel, ProviderConfig};
pub use recovery_config::{FallbackEntry, RecoveryConfig};
pub use resolve::{resolve, KeyProvenance, KeySource, LockOwner, Resolved};
pub use runtime_config::{DispatchConfig, RuntimeConfig};
pub use scm_config::{
    IssuesDefault, IssuesSection, ScmDefault, ScmPlatformConfig, ScmRule, ScmSection,
};
pub use storage_config::StorageConfig;
pub use triggers_config::{PollSourceEntry, PollSourceSpec, TriggersConfig};
pub use update_config::UpdateConfig;

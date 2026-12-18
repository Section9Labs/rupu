//! Agent file format. `.md` with YAML frontmatter; body is the system
//! prompt.
//!
//! Compatibility: matches Okesu / Claude conventions (frontmatter
//! keys: `name`, `description`, `provider`, `model`, `tools`,
//! `maxTurns`, `permissionMode`). Unknown fields are rejected at parse
//! time so typos like `permision_mode` surface as errors.

use rupu_coverage::ConcernsBlock;
use rupu_providers::model_tier::{ContextWindow, ThinkingLevel};
use rupu_providers::types::{
    ContextManagement, CyberAccessProgram, OutputFormat, Speed, ThinkingDisplay,
};
use rupu_providers::AuthMode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors that can occur while parsing an agent spec file.
#[derive(Debug, Error)]
pub enum AgentSpecParseError {
    #[error("missing frontmatter delimiter (expected ---)")]
    MissingFrontmatter,
    #[error("yaml: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frontmatter {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    auth: Option<AuthMode>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default, rename = "maxTurns")]
    max_turns: Option<u32>,
    #[serde(default, rename = "permissionMode")]
    permission_mode: Option<String>,
    /// Anthropic-specific opt-out for the canonical OAuth system-prompt
    /// prefix on this agent. `None` (default) leaves the prefix on for
    /// OAuth requests; `Some(false)` disables it. No effect when the
    /// resolved provider/auth is not Anthropic OAuth.
    #[serde(default, rename = "anthropicOauthPrefix")]
    anthropic_oauth_prefix: Option<bool>,
    /// Anthropic prompt caching opt-out (default on). `false` disables the
    /// explicit `cache_control` breakpoints for this agent — e.g. when its
    /// provider is an Anthropic-compatible gateway that rejects them. `None`
    /// (default) defers to `[providers.<name>] prompt_cache`; any explicit
    /// value here wins over the provider config. No effect on non-Anthropic
    /// providers.
    #[serde(default, rename = "anthropicPromptCache")]
    anthropic_prompt_cache: Option<bool>,
    /// Reasoning / thinking effort level. Accepts the canonical
    /// `auto|minimal|low|medium|high|max` plus aliases `adaptive`
    /// (= auto) and `xhigh` (= max). Each provider maps to its native
    /// shape:
    /// - Anthropic adaptive models (4.6+ and the Claude-5 family): `auto`
    ///   → `thinking.type: adaptive` with no effort knob; any other level
    ///   → `thinking.type: adaptive` + `output_config.effort`
    ///   (`minimal`/`low`→`low`, `medium`→`medium`, `high`→`high`,
    ///   `max`→`max`).
    /// - Anthropic pre-4.6 / Haiku: `thinking.budget_tokens: <n>` scaled
    ///   from the level (`auto` → adaptive on the OAuth path).
    /// - OpenAI / Copilot: `reasoning.effort: <name>` (`max`→`xhigh`).
    /// - Gemini: `generationConfig.thinkingConfig.thinkingBudget`.
    #[serde(default)]
    effort: Option<ThinkingLevel>,
    /// What reasoning the model returns (`thinking.display`): `summarized`
    /// (default), `omitted`, or `updates`. A display hint, honored only by
    /// Anthropic adaptive models (4.6+ / Claude-5); other providers and the
    /// pre-4.6 `budget_tokens` path ignore it. `updates` (between-tool
    /// progress notes) needs a capable model (fable-5/5-1, mythos-5-1,
    /// opus-5-5, sonnet-5-5) and degrades to `summarized` on any other.
    #[serde(default, rename = "thinkingDisplay")]
    thinking_display: Option<ThinkingDisplay>,
    /// Desired context-window tier. `default` or omitted picks the
    /// model's native window; `1m` (alias `1M`, `one_million`) opts
    /// into the 1M-token window. Anthropic Sonnet/Opus 4 honor this on
    /// the api-key path by adding the `context-1m-2025-08-07` beta;
    /// the OAuth path always includes that beta via the static CSV.
    /// Other providers ignore this for now.
    #[serde(default, rename = "contextWindow")]
    context_window: Option<ContextWindow>,
    /// Output-format hint. `text` (default) leaves the model free
    /// to choose; `json` constrains the response to parse as JSON.
    /// Anthropic emits as `output_config.format`; OpenAI emits as
    /// `response_format.type: "json_object"`. Other providers
    /// currently ignore this.
    #[serde(default, rename = "outputFormat")]
    output_format: Option<OutputFormat>,
    /// JSON Schema for Anthropic structured outputs. When present,
    /// `outputFormat: json` agents get a guaranteed schema-conforming
    /// response via Anthropic's `output_config.format = {type:
    /// "json_schema", schema: <this value>}`. Declared inline as a
    /// YAML mapping so an agent stays a single self-contained `.md`
    /// file; `serde_yaml` deserializes it straight into a JSON
    /// `serde_json::Value`. `None` (default) preserves today's
    /// prompt-driven-only `outputFormat: json` behavior — Anthropic
    /// mandates a real schema for `format`, so no schema means no
    /// `output_config.format` is emitted at all.
    #[serde(default, rename = "outputSchema")]
    output_schema: Option<serde_json::Value>,
    /// Anthropic-only soft cap on output tokens. The model
    /// self-paces toward this budget — distinct from `maxTurns`,
    /// which is a hard ceiling. Emitted as
    /// `output_config.task_budget`. Ignored by other providers.
    #[serde(default, rename = "anthropicTaskBudget")]
    anthropic_task_budget: Option<u32>,
    /// Anthropic-only auto context-management strategy. When set,
    /// the server transparently drops earlier `tool_use` /
    /// `tool_result` blocks if the conversation would otherwise
    /// overflow. Emitted as
    /// `context_management: { type: "tool_clearing" }`. Ignored by
    /// other providers.
    #[serde(default, rename = "anthropicContextManagement")]
    anthropic_context_management: Option<ContextManagement>,
    /// Anthropic-only fast-mode toggle. Account-gated; sending
    /// `fast` from an account without the feature returns 400.
    /// Emitted as the top-level `speed: "fast"` body field.
    /// Ignored by other providers.
    #[serde(default, rename = "anthropicSpeed")]
    anthropic_speed: Option<Speed>,
    /// OpenAI Daybreak access program for the `cyber` capability. `standard`
    /// (the default tier), `daybreak_blue` (defensive), or `daybreak_red`
    /// (offensive). Emitted by the openai-codex provider as the Responses
    /// API `access_programs: { cyber: <value> }`. The organization/project
    /// must already be approved for the program, and the value must match
    /// the model (e.g. a `*-cyber` model takes `daybreak_red`); this only
    /// selects the program per request. Ignored by every other provider.
    /// A `rupu run --cyber` flag and a provider model-config default both
    /// override / back-fill this; see `docs/agent-format.md`.
    #[serde(default)]
    cyber: Option<CyberAccessProgram>,
    /// Allowlist of agent names this agent is permitted to dispatch
    /// via the `dispatch_agent` / `dispatch_agents_parallel` tools.
    /// `None` = the agent doesn't dispatch any children (default for
    /// most agents). The dispatch tools fail at invocation if the
    /// requested agent isn't in this list. See
    /// `docs/superpowers/specs/2026-05-08-rupu-sub-agent-dispatch-design.md`.
    #[serde(default, rename = "dispatchableAgents")]
    dispatchable_agents: Option<Vec<String>>,
    /// Per-agent allowlist of workflows this agent can start with
    /// `dispatch {kind: workflow}`.
    #[serde(default, rename = "dispatchableWorkflows")]
    dispatchable_workflows: Option<Vec<String>>,
    #[serde(default)]
    messaging: Option<bool>,
    /// Coverage concerns block. When present, the runner flattens the
    /// catalog, writes a snapshot to `.rupu/coverage/<target>/catalog.yaml`,
    /// injects the 4 coverage tools, and prepends the catalog to the
    /// system prompt.
    #[serde(default)]
    concerns: Option<ConcernsBlock>,
    /// Optional pin for the per-request output-token cap (`max_tokens` in the
    /// LLM request). When set it overrides the cap discovered from the
    /// provider's model list; when neither is known, Anthropic gets 8192 and
    /// other providers get no cap. Pin it for agents that emit large output
    /// (e.g. writing reports) — note extended thinking (`effort`) draws from
    /// this same budget.
    #[serde(default, rename = "maxTokens")]
    max_tokens: Option<u32>,
    /// Model context-window size in tokens. When set, enables proactive
    /// LLM context compaction: the runner summarises older turns before
    /// the next turn when the previous turn's input exceeded
    /// `compactAtPercent` of this value. Absent → compaction disabled.
    #[serde(default, rename = "contextWindowTokens")]
    context_window_tokens: Option<u32>,
    /// Percentage of `contextWindowTokens` at which to trigger compaction.
    /// Defaults to 80 when `contextWindowTokens` is set and this is
    /// omitted. Clamped to `[10, 95]`.
    #[serde(default, rename = "compactAtPercent")]
    compact_at_percent: Option<u8>,
    /// Findings contract when no workflow step or workflow default overrides
    /// it: `full` (a complete report) or `summary`. Absent => `full`.
    #[serde(default, rename = "findingsProfile")]
    findings_profile: Option<rupu_coverage::FindingProfile>,
    /// Skills this agent may load (`skills.load`): exact names, `global:x` /
    /// `project:x`, `*` (every global skill) or `project:*`.
    #[serde(default)]
    skills: Option<Vec<String>>,
    /// Skills whose bodies are always in this agent's system prompt.
    #[serde(default, rename = "preloadSkills")]
    preload_skills: Option<Vec<String>>,
    /// Ordered fallback chain tried when this agent's model cannot be used.
    /// Wins over the `[recovery].fallbacks` config table. Absent → the table.
    #[serde(default)]
    fallbacks: Option<Vec<rupu_config::FallbackEntry>>,
}

/// Parsed agent file. The body of the markdown is the system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSpec {
    pub name: String,
    pub description: Option<String>,
    pub provider: Option<String>,
    pub auth: Option<AuthMode>,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    pub max_turns: Option<u32>,
    pub permission_mode: Option<String>,
    pub anthropic_oauth_prefix: Option<bool>,
    /// Anthropic prompt caching opt-out — see the `anthropicPromptCache`
    /// frontmatter doc comment on `Frontmatter`.
    pub anthropic_prompt_cache: Option<bool>,
    pub effort: Option<ThinkingLevel>,
    pub context_window: Option<ContextWindow>,
    pub output_format: Option<OutputFormat>,
    /// JSON Schema for Anthropic structured outputs. See the
    /// `outputSchema` frontmatter doc comment on `Frontmatter`.
    pub output_schema: Option<serde_json::Value>,
    pub anthropic_task_budget: Option<u32>,
    pub anthropic_context_management: Option<ContextManagement>,
    pub anthropic_speed: Option<Speed>,
    /// OpenAI Daybreak `cyber` access program. See the `cyber` frontmatter
    /// field. Emitted by the openai-codex provider as
    /// `access_programs: { cyber: <value> }`; ignored by other providers.
    pub cyber: Option<CyberAccessProgram>,
    /// Reasoning display hint (`thinking.display`). See the `thinkingDisplay`
    /// frontmatter field.
    pub thinking_display: Option<ThinkingDisplay>,
    /// Per-agent allowlist of the agents this agent can start with
    /// `dispatch` (any kind but `workflow`).
    pub dispatchable_agents: Option<Vec<String>>,
    /// Per-agent allowlist of the workflows this agent can start with
    /// `dispatch {kind: workflow}`.
    pub dispatchable_workflows: Option<Vec<String>>,
    /// `messaging:` frontmatter (spec F1d D4): `Some(false)` turns the
    /// messaging tools off wherever this agent runs.
    pub messaging: Option<bool>,
    /// Coverage concerns block parsed from `concerns:` frontmatter.
    pub concerns: Option<ConcernsBlock>,
    /// Optional agent pin for the per-request output-token cap, overriding the
    /// cap discovered from the provider's model list. When neither is known,
    /// Anthropic gets 8192 and other providers get no cap.
    pub max_tokens: Option<u32>,
    /// Model context-window size in tokens. When set, enables LLM context compaction.
    pub context_window_tokens: Option<u32>,
    /// Compact-at percentage threshold. See `compactAtPercent` frontmatter.
    pub compact_at_percent: Option<u8>,
    /// Findings contract for this agent. See `findingsProfile` frontmatter.
    pub findings_profile: Option<rupu_coverage::FindingProfile>,
    /// Skill grants from the `skills:` frontmatter key.
    pub skills: Option<Vec<String>>,
    /// Always-loaded skills from the `preloadSkills:` frontmatter key.
    pub preload_skills: Option<Vec<String>>,
    /// Fallback chain from the `fallbacks:` frontmatter key.
    pub fallbacks: Option<Vec<rupu_config::FallbackEntry>>,
    pub system_prompt: String,
    /// The full original file text (frontmatter + body) verbatim. Lets the CP
    /// render the definition source with syntax highlighting; agents are
    /// matched by parsed `name` (not file stem), so the source path is not
    /// cleanly recoverable downstream — keeping the raw text here is the clean
    /// home for it.
    pub raw: String,
}

impl AgentSpec {
    /// Parse a string containing the full agent file (frontmatter +
    /// body). The frontmatter must be delimited by `---` lines at the
    /// very start; everything after the second `---` is the body.
    pub fn parse(s: &str) -> Result<Self, AgentSpecParseError> {
        let raw = s.to_string();
        let s = s
            .strip_prefix("---\n")
            .ok_or(AgentSpecParseError::MissingFrontmatter)?;
        let end = s
            .find("\n---\n")
            .or_else(|| s.find("\n---"))
            .ok_or(AgentSpecParseError::MissingFrontmatter)?;
        let yaml = &s[..end];
        let body = s[end..]
            .trim_start_matches('\n')
            .trim_start_matches("---")
            .trim_start_matches('\n');
        let fm: Frontmatter = serde_yaml::from_str(yaml)?;
        Ok(AgentSpec {
            name: fm.name,
            description: fm.description,
            provider: fm.provider,
            auth: fm.auth,
            model: fm.model,
            tools: fm.tools,
            max_turns: fm.max_turns,
            permission_mode: fm.permission_mode,
            anthropic_oauth_prefix: fm.anthropic_oauth_prefix,
            anthropic_prompt_cache: fm.anthropic_prompt_cache,
            effort: fm.effort,
            context_window: fm.context_window,
            output_format: fm.output_format,
            output_schema: fm.output_schema,
            anthropic_task_budget: fm.anthropic_task_budget,
            anthropic_context_management: fm.anthropic_context_management,
            anthropic_speed: fm.anthropic_speed,
            cyber: fm.cyber,
            thinking_display: fm.thinking_display,
            dispatchable_agents: fm.dispatchable_agents,
            dispatchable_workflows: fm.dispatchable_workflows,
            messaging: fm.messaging,
            concerns: fm.concerns,
            max_tokens: fm.max_tokens,
            context_window_tokens: fm.context_window_tokens,
            compact_at_percent: fm.compact_at_percent,
            findings_profile: fm.findings_profile,
            skills: fm.skills,
            preload_skills: fm.preload_skills,
            fallbacks: fm.fallbacks,
            system_prompt: body.to_string(),
            raw,
        })
    }

    /// Read + parse an agent file from disk.
    pub fn parse_file(path: &std::path::Path) -> Result<Self, AgentSpecParseError> {
        let s = std::fs::read_to_string(path)?;
        Self::parse(&s)
    }

    /// Check the `tools:` list against the tool catalog (D8): every entry
    /// must name a known tool or namespace, by the grant grammar. Names
    /// only — whether a run can serve a tool is the run's question. A typo
    /// is an error with a did-you-mean, never a silently missing tool.
    pub fn validate_tools(&self) -> Result<(), rupu_tools::GrantError> {
        let Some(tools) = &self.tools else {
            return Ok(());
        };
        let catalog = rupu_tools::ToolCatalog::builtin();
        catalog.validate_names(tools)?;
        if self.messaging_off() {
            if let Some(name) = catalog.naming_service(tools, rupu_tools::Service::MessageBus) {
                return Err(rupu_tools::GrantError::MessagingOff {
                    name: name.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Whether `messaging: false` turns this agent's messaging tools off
    /// (spec F1d D4).
    pub fn messaging_off(&self) -> bool {
        self.messaging == Some(false)
    }

    pub fn declares_skills(&self) -> bool {
        self.skills.as_ref().is_some_and(|v| !v.is_empty())
            || self.preload_skills.as_ref().is_some_and(|v| !v.is_empty())
    }
}

#[cfg(test)]
mod compaction_config_tests {
    use super::AgentSpec;

    #[test]
    fn parses_context_compaction_fields() {
        let src = "---
name: test
contextWindowTokens: 1000000
compactAtPercent: 75
---
You are a test agent.
";
        let spec = AgentSpec::parse(src).expect("parse ok");
        assert_eq!(spec.context_window_tokens, Some(1_000_000));
        assert_eq!(spec.compact_at_percent, Some(75));
    }

    #[test]
    fn compaction_fields_absent_yields_none() {
        let src = "---
name: test
---
You are a test agent.
";
        let spec = AgentSpec::parse(src).expect("parse ok");
        assert_eq!(spec.context_window_tokens, None);
        assert_eq!(spec.compact_at_percent, None);
    }

    #[test]
    fn parses_thinking_display() {
        let s = "---\nname: a\nthinkingDisplay: omitted\n---\nbody\n";
        assert_eq!(
            AgentSpec::parse(s).unwrap().thinking_display,
            Some(rupu_providers::types::ThinkingDisplay::Omitted)
        );
        let s = "---\nname: a\nthinkingDisplay: updates\n---\nbody\n";
        assert_eq!(
            AgentSpec::parse(s).unwrap().thinking_display,
            Some(rupu_providers::types::ThinkingDisplay::Updates)
        );
        // Absent → None (the provider defaults to summarized).
        let s = "---\nname: a\n---\nbody\n";
        assert_eq!(AgentSpec::parse(s).unwrap().thinking_display, None);
        // Unknown value is rejected at parse time (clarifies the valid set).
        let s = "---\nname: a\nthinkingDisplay: verbose\n---\nbody\n";
        assert!(AgentSpec::parse(s).is_err());
    }

    #[test]
    fn parses_skill_keys() {
        let s = AgentSpec::parse(
            "---\nname: a\nskills: [code-review, \"project:*\"]\npreloadSkills: [report-style]\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(
            s.skills,
            Some(vec!["code-review".to_string(), "project:*".to_string()])
        );
        assert_eq!(s.preload_skills, Some(vec!["report-style".to_string()]));
        assert!(s.declares_skills());
        assert!(!AgentSpec::parse("---\nname: b\n---\nbody\n")
            .unwrap()
            .declares_skills());
    }

    #[test]
    fn parses_findings_profile() {
        let s = "---\nname: a\nfindingsProfile: summary\n---\nbody\n";
        let spec = AgentSpec::parse(s).unwrap();
        assert_eq!(
            spec.findings_profile,
            Some(rupu_coverage::FindingProfile::Summary)
        );
        let s = "---\nname: a\n---\nbody\n";
        assert_eq!(AgentSpec::parse(s).unwrap().findings_profile, None);
    }

    #[test]
    fn parses_cyber_access_program() {
        let s = "---\nname: a\nprovider: openai-codex\nmodel: gpt-5.6-cyber\ncyber: daybreak_red\n---\nbody\n";
        let spec = AgentSpec::parse(s).unwrap();
        assert_eq!(
            spec.cyber,
            Some(rupu_providers::types::CyberAccessProgram::DaybreakRed)
        );

        let s = "---\nname: a\ncyber: daybreak_blue\n---\nbody\n";
        assert_eq!(
            AgentSpec::parse(s).unwrap().cyber,
            Some(rupu_providers::types::CyberAccessProgram::DaybreakBlue)
        );

        // Omitted → None; an unknown value is a parse error.
        assert_eq!(
            AgentSpec::parse("---\nname: a\n---\nbody\n").unwrap().cyber,
            None
        );
        assert!(AgentSpec::parse("---\nname: a\ncyber: daybreak_rad\n---\nbody\n").is_err());
    }

    #[test]
    fn parses_fallbacks() {
        let s = "---\nname: a\nfallbacks:\n  - model: claude-opus-4-8\n  - provider: openai-codex\n    model: gpt-5.6-cyber\n---\nbody\n";
        let spec = AgentSpec::parse(s).unwrap();
        assert_eq!(
            spec.fallbacks,
            Some(vec![
                rupu_config::FallbackEntry {
                    provider: None,
                    model: "claude-opus-4-8".into()
                },
                rupu_config::FallbackEntry {
                    provider: Some("openai-codex".into()),
                    model: "gpt-5.6-cyber".into()
                },
            ])
        );
        let s = "---\nname: a\n---\nbody\n";
        assert_eq!(AgentSpec::parse(s).unwrap().fallbacks, None);
        let s = "---\nname: a\nfallbacks:\n  - model: m\n    bogus: 1\n---\nbody\n";
        assert!(AgentSpec::parse(s).is_err());
    }

    #[test]
    fn parse_preserves_raw_file_text() {
        let src = "---
name: test
model: opus
---
You are a test agent.
";
        let spec = AgentSpec::parse(src).expect("parse ok");
        // `raw` holds the full original file text verbatim (frontmatter + body),
        // so the CP can show the definition source with syntax highlighting.
        assert_eq!(spec.raw, src);
    }
}

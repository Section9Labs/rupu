use serde::{Deserialize, Serialize};

pub use crate::stop::{
    FallbackHop, RefusalDetail, RefusalSource, ServedBy, Stop, StopReason, WireStop,
};

/// Role in a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// A content block within a message.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },

    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },

    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },

    /// Model reasoning/thinking, provider-agnostic.
    ///
    /// `raw` is the producing provider's original block, echoed back to that
    /// provider **byte-exact** on the next turn. It is never parsed, edited, or
    /// reconstructed — the API rejects modified blocks. `text` is the readable
    /// summary for the transcript/UI only.
    #[serde(rename = "reasoning")]
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// Canonical provider tag. Gates the echo: a provider emits `raw` iff
        /// this matches its own tag. Deliberately NOT gated on `model` —
        /// thinking blocks replay across models fine, and stripping them is
        /// what triggers ordering/signature 400s.
        provider: String,
        /// Informational only (transcript/debugging). Never an echo gate.
        model: String,
        raw: serde_json::Value,
    },

    /// An Anthropic server-side fallback boundary (`{"type":"fallback",
    /// "from":{"model":…},"to":{"model":…}}` on the wire). Echoed back to
    /// Anthropic in place; every other provider's request builder drops it.
    #[serde(rename = "fallback")]
    Fallback {
        from_model: String,
        to_model: String,
    },

    /// A block rupu doesn't model, kept verbatim with its producing provider
    /// (spec 2026-10-01 §4.5). Rendered, never interpreted, and never sent
    /// back to a provider — every request builder drops it.
    #[serde(rename = "unknown")]
    Unknown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        raw: serde_json::Value,
    },
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "type")]
        enum Known {
            #[serde(rename = "text")]
            Text { text: String },
            #[serde(rename = "tool_use")]
            ToolUse {
                id: String,
                name: String,
                input: serde_json::Value,
            },
            #[serde(rename = "tool_result")]
            ToolResult {
                tool_use_id: String,
                content: String,
                #[serde(default)]
                is_error: bool,
            },
            #[serde(rename = "reasoning")]
            Reasoning {
                #[serde(default)]
                text: Option<String>,
                provider: String,
                model: String,
                raw: serde_json::Value,
            },
            #[serde(rename = "fallback")]
            Fallback {
                from_model: String,
                to_model: String,
            },
            #[serde(rename = "unknown")]
            Unknown {
                #[serde(default)]
                provider: Option<String>,
                raw: serde_json::Value,
            },
        }
        let value = serde_json::Value::deserialize(d)?;
        let tag = value
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();
        let known = matches!(
            tag,
            "text" | "tool_use" | "tool_result" | "reasoning" | "fallback" | "unknown"
        );
        if !known {
            // Any unrecognized tag (including the legacy literal "Unknown")
            // keeps the whole object so nothing the provider sent is lost.
            return Ok(ContentBlock::Unknown {
                provider: None,
                raw: value,
            });
        }
        let k: Known = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(match k {
            Known::Text { text } => ContentBlock::Text { text },
            Known::ToolUse { id, name, input } => ContentBlock::ToolUse { id, name, input },
            Known::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            },
            Known::Reasoning {
                text,
                provider,
                model,
                raw,
            } => ContentBlock::Reasoning {
                text,
                provider,
                model,
                raw,
            },
            Known::Fallback {
                from_model,
                to_model,
            } => ContentBlock::Fallback {
                from_model,
                to_model,
            },
            Known::Unknown { provider, raw } => ContentBlock::Unknown { provider, raw },
        })
    }
}

/// A conversation message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn user(text: &str) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    pub fn assistant(text: &str) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    pub fn tool_result(tool_use_id: &str, content: &str, is_error: bool) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: tool_use_id.to_string(),
                content: content.to_string(),
                is_error,
            }],
        }
    }
}

/// A tool definition for the LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// Token usage for a request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    /// The WHOLE prompt, including cache reads and cache writes, for every
    /// provider. Anthropic's wire `input_tokens` excludes both, so
    /// `anthropic.rs` normalizes at the provider boundary.
    pub input_tokens: u32,
    pub output_tokens: u32,
    /// Prompt tokens served from the provider's prompt cache (cache reads) —
    /// a SUBSET of `input_tokens`.
    // The `cache_read_input_tokens` alias is legacy and harmless: Anthropic
    // wire usage is now parsed by `anthropic::AnthropicWireUsage`, which
    // normalizes at the provider boundary. Never normalize in this
    // Deserialize — the broker also uses it for already-normalized values.
    #[serde(default, alias = "cache_read_input_tokens")]
    pub cached_tokens: u32,
    /// Prompt tokens written to the provider's prompt cache on this call — a
    /// SUBSET of `input_tokens`, like `cached_tokens` (cache reads).
    /// Anthropic reports it as `cache_creation_input_tokens`, OpenAI's
    /// Responses API as `input_tokens_details.cache_write_tokens`; billed at
    /// the cache-write rate.
    #[serde(default)]
    pub cache_write_tokens: u32,
    /// The share of `cache_write_tokens` written at the vendor's LONG cache
    /// lifetime (Anthropic's 1-hour TTL, OpenAI's 12-hour one), which bills
    /// at a higher write rate.
    #[serde(default)]
    pub cache_write_long_tokens: u32,
    /// The provider gave no cache-write count for this call (OpenAI reports
    /// it "when available"), as opposed to reporting zero. Writes it made
    /// are then inside `input_tokens` and priced as plain input, so a cost
    /// on a model that bills writes is only an estimate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_write_unreported: bool,
    /// Reasoning/"thinking" tokens, billed separately from `output_tokens`.
    ///
    /// Only Gemini populates this (from `usageMetadata.thoughtsTokenCount`,
    /// reported *outside* `candidatesTokenCount`) — `gemini-2.5-pro` thinks
    /// by default, so leaving this unread silently loses billed tokens from
    /// both the transcript and the cost calculation (I-48). Anthropic's
    /// `output_tokens` and the openai-compatible path's `completion_tokens`
    /// already *include* reasoning tokens in their single output count, so
    /// their parse sites correctly leave this at the default `0` — it is a
    /// Gemini-specific correction, not a general reasoning-token feature.
    #[serde(default)]
    pub reasoning_tokens: u32,
}

/// A request to an LLM provider.
///
/// `Default` is derived so callers can use `..Default::default()`
/// to fill in fields they don't care about (especially the
/// optional reasoning / context / output-format / fast-mode
/// knobs). The `model` field defaults to an empty string — that's
/// not a valid send target, but no production path constructs
/// `LlmRequest::default()` and sends it; the derive is purely an
/// ergonomic convenience for partial literals and tests.
#[derive(Debug, Clone, Default)]
pub struct LlmRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    /// Output-token cap. `None` means neither pinned nor discovered: providers
    /// where the cap is optional omit it (the model's own max applies);
    /// Anthropic sends `model_limits::ANTHROPIC_FALLBACK_MAX_TOKENS`
    /// (spec 2026-09-30 §6.3).
    pub max_tokens: Option<u32>,
    pub tools: Vec<ToolDefinition>,
    /// Identity of the requesting cell (for cost tracking and audit).
    pub cell_id: Option<String>,
    /// Distributed trace ID propagated from the originating request.
    pub trace_id: Option<String>,
    /// Unified reasoning/effort level. Providers that support reasoning
    /// translate this to their native format; others silently ignore it.
    pub thinking: Option<crate::model_tier::ThinkingLevel>,
    /// Desired context-window tier. Anthropic 1M-context is gated on
    /// the `context-1m-2025-08-07` beta header; setting this to
    /// `OneMillion` ensures the beta is sent on api-key requests (the
    /// OAuth path already includes it via the static beta CSV). Other
    /// providers currently ignore this.
    pub context_window: Option<crate::model_tier::ContextWindow>,
    /// Task type for smart routing. Set by TaskClassifier or explicitly by caller.
    pub task_type: Option<crate::task_classifier::TaskType>,
    /// Cross-provider output-format hint. Anthropic emits as
    /// `output_config.format`; OpenAI emits as `response_format.type`
    /// (with the right shape per their schema). `None` leaves the
    /// model free to choose. Other providers currently ignore this.
    pub output_format: Option<OutputFormat>,
    /// JSON Schema for Anthropic structured outputs. When present,
    /// Anthropic emits `output_config.format = {type: "json_schema",
    /// schema: <this value>}`, which guarantees schema-conforming
    /// output. Anthropic requires a real schema for `format` — there
    /// is no schema-less JSON mode — so this is `None` unless the
    /// agent declares an `outputSchema`. Other providers currently
    /// ignore this.
    pub output_schema: Option<serde_json::Value>,
    /// Anthropic-only soft cap on output tokens. Distinct from
    /// `max_tokens` (hard ceiling): the model self-paces toward this
    /// budget. Emitted as `output_config.task_budget`. Ignored by
    /// other providers.
    pub anthropic_task_budget: Option<u32>,
    /// Anthropic-only auto context-management strategy. Emitted as
    /// `context_management: { type: "tool_clearing", ... }`. Lets
    /// the server transparently drop earlier `tool_use` /
    /// `tool_result` blocks when the conversation would otherwise
    /// overflow. Ignored by other providers.
    pub anthropic_context_management: Option<ContextManagement>,
    /// Anthropic-only fast-mode toggle. Account-gated; sending
    /// `Speed::Fast` from an account that doesn't have the feature
    /// enabled returns 400. Emitted as the top-level `speed: "fast"`
    /// body field. Ignored by other providers.
    pub anthropic_speed: Option<Speed>,
    /// Per-request prompt-caching opt-out (spec 2026-09-29 §9). When `true`,
    /// the Anthropic client emits no `cache_control` breakpoints for this
    /// request even when caching is enabled on the client. For one-off
    /// requests whose prefix nothing will ever re-read — e.g. the compaction
    /// summary call, which has its own system prompt and no tools — where a
    /// cache write would cost 1.25× input for no later read. Defaults to
    /// `false` (the client-level setting decides). Ignored by other
    /// providers.
    pub disable_prompt_cache: bool,
    /// What reasoning the model returns (`thinking.display`). `None` =
    /// the provider default, which for Anthropic adaptive models is
    /// `summarized` (so reasoning capture stays non-empty). Only Anthropic
    /// honors it, and only on the adaptive paths; other providers and the
    /// fixed `budget_tokens` path ignore it. See [`ThinkingDisplay`].
    pub thinking_display: Option<ThinkingDisplay>,
    /// OpenAI Daybreak "cyber" access program (Responses API). When set,
    /// the Codex client emits `access_programs: { cyber: <value> }` on the
    /// request body. The organization/project must already be approved for
    /// the program; this only *selects* it per request, it does not grant
    /// access, and the value must match the model (e.g. a `daybreak_red`
    /// value against a `*-sol` model returns `invalid_access_program`).
    /// `None` sends no `access_programs` object (the account default
    /// applies). Ignored by every other provider.
    pub openai_cyber_access: Option<CyberAccessProgram>,
}

/// OpenAI Daybreak "cyber" access program (`access_programs.cyber` on the
/// Responses API). Selects which program a request runs under — it does not
/// grant access, so the organization/project must already be approved. See
/// <https://developers.openai.com/api/docs/guides/daybreak>.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CyberAccessProgram {
    /// No cyber program — the ordinary access tier.
    Standard,
    /// The Daybreak "blue" (defensive) program.
    DaybreakBlue,
    /// The Daybreak "red" (offensive) program.
    DaybreakRed,
}

impl CyberAccessProgram {
    /// The wire / frontmatter / config / CLI token: `standard`,
    /// `daybreak_blue`, or `daybreak_red`.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::DaybreakBlue => "daybreak_blue",
            Self::DaybreakRed => "daybreak_red",
        }
    }
}

impl std::fmt::Display for CyberAccessProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_wire())
    }
}

impl std::str::FromStr for CyberAccessProgram {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "standard" => Ok(Self::Standard),
            "daybreak_blue" => Ok(Self::DaybreakBlue),
            "daybreak_red" => Ok(Self::DaybreakRed),
            other => Err(format!(
                "unknown cyber access program {other:?}: expected `standard`, `daybreak_blue`, or `daybreak_red`"
            )),
        }
    }
}

/// Output-format hint passed to providers that support structured
/// outputs. Anthropic and OpenAI map this onto their respective
/// body fields; other providers ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    Text,
    Json,
}

/// Anthropic auto context-management strategy. Today the server
/// supports `tool_clearing`; the enum is open to keep room for
/// future strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextManagement {
    /// Drop earlier `tool_use` / `tool_result` blocks when the
    /// conversation would otherwise overflow. Latest tool calls and
    /// the assistant's final reasoning are preserved.
    ToolClearing,
}

/// Anthropic fast-mode toggle. Currently a single-variant enum
/// because that's all the server accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speed {
    Fast,
}

/// What reasoning the model returns alongside its answer — the
/// `thinking.display` knob on Anthropic adaptive-thinking models.
/// A cross-provider-shaped hint (like [`crate::model_tier::ThinkingLevel`]):
/// only Anthropic honors it today, and only on the adaptive paths (the
/// fixed `budget_tokens` path carries no `display`, and sending one there
/// 400s). Other providers ignore it.
///
/// - `Summarized`: a readable summary of the reasoning is returned and
///   captured into the transcript. The default when a request leaves
///   `thinking_display` unset.
/// - `Omitted`: thinking runs (and is billed) but its text comes back
///   empty — a quieter, cheaper transcript.
/// - `Updates`: between-tool-call progress notes instead of reasoning.
///   Needs the `thinking-display-updates-2026-08-18` beta and is
///   restricted to a small model set (see
///   `anthropic::supports_thinking_display_updates`); on any other model
///   the Anthropic client degrades it to `Summarized`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplay {
    Summarized,
    Omitted,
    Updates,
}

/// A complete response from an LLM provider.
#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub id: String,
    pub model: String,
    pub content: Vec<ContentBlock>,
    /// How the reply ended — always present (spec 2026-10-01 §4.1).
    pub stop: Stop,
    pub usage: Usage,
}

impl LlmResponse {
    /// Extract the text content from the response, if any.
    pub fn text(&self) -> Option<&str> {
        self.content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
    }

    /// Extract all tool use blocks from the response.
    pub fn tool_calls(&self) -> Vec<&ContentBlock> {
        self.content
            .iter()
            .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
            .collect()
    }

    /// Concatenated readable reasoning for this turn, if any.
    ///
    /// Blocks with no readable text (redacted, or `display: "omitted"`) are
    /// skipped here but still round-trip via their `raw` payload.
    pub fn reasoning_text(&self) -> Option<String> {
        let parts: Vec<&str> = self
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Reasoning { text: Some(t), .. } if !t.is_empty() => Some(t.as_str()),
                _ => None,
            })
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }
}

/// Events emitted during streaming via the callback.
/// The complete `LlmResponse` is returned by `stream()` — not delivered via callback.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// A chunk of text content.
    TextDelta(String),
    /// Current provider-reported usage snapshot while streaming.
    UsageSnapshot(Usage),
    /// A tool use block is starting.
    ToolUseStart { id: String, name: String },
    /// A chunk of tool input JSON.
    InputJsonDelta(String),
    /// A chunk of reasoning/thinking text.
    ReasoningDelta(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_message_user_constructor() {
        let msg = Message::user("hello");
        assert_eq!(msg.role, Role::User);
        assert_eq!(msg.content.len(), 1);
        match &msg.content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "hello"),
            _ => panic!("expected Text block"),
        }
    }

    #[test]
    fn test_message_assistant_constructor() {
        let msg = Message::assistant("hi there");
        assert_eq!(msg.role, Role::Assistant);
    }

    #[test]
    fn test_message_tool_result_constructor() {
        let msg = Message::tool_result("tool_123", "result data", false);
        assert_eq!(msg.role, Role::User);
        match &msg.content[0] {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_use_id, "tool_123");
                assert_eq!(content, "result data");
                assert!(!is_error);
            }
            _ => panic!("expected ToolResult block"),
        }
    }

    #[test]
    fn test_content_block_text_serde() {
        let block = ContentBlock::Text {
            text: "hello".into(),
        };
        let json = serde_json::to_string(&block).unwrap();
        assert!(json.contains("\"type\":\"text\""));
        let roundtripped: ContentBlock = serde_json::from_str(&json).unwrap();
        assert_eq!(block, roundtripped);
    }

    #[test]
    fn test_content_block_tool_use_serde() {
        let block = ContentBlock::ToolUse {
            id: "toolu_123".into(),
            name: "read_file".into(),
            input: serde_json::json!({"path": "/tmp/test.txt"}),
        };
        let json = serde_json::to_string(&block).unwrap();
        assert!(json.contains("\"type\":\"tool_use\""));
        let roundtripped: ContentBlock = serde_json::from_str(&json).unwrap();
        assert_eq!(block, roundtripped);
    }

    #[test]
    fn test_stop_reason_serde() {
        let sr = StopReason::ToolUse;
        let json = serde_json::to_string(&sr).unwrap();
        assert_eq!(json, "\"tool_use\"");
        let roundtripped: StopReason = serde_json::from_str(&json).unwrap();
        assert_eq!(sr, roundtripped);
    }

    #[test]
    fn test_role_serde() {
        let role = Role::Assistant;
        let json = serde_json::to_string(&role).unwrap();
        assert_eq!(json, "\"assistant\"");
    }

    #[test]
    fn test_llm_response_text_helper() {
        let response = LlmResponse {
            id: "msg_123".into(),
            model: "claude-sonnet-4-6".into(),
            content: vec![ContentBlock::Text {
                text: "Hello!".into(),
            }],
            stop: Stop::synthetic(StopReason::EndTurn, "mock"),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        };
        assert_eq!(response.text(), Some("Hello!"));
        assert!(response.tool_calls().is_empty());
    }

    #[test]
    fn test_llm_response_tool_calls_helper() {
        let response = LlmResponse {
            id: "msg_456".into(),
            model: "claude-sonnet-4-6".into(),
            content: vec![
                ContentBlock::Text {
                    text: "Let me check.".into(),
                },
                ContentBlock::ToolUse {
                    id: "toolu_1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({}),
                },
            ],
            stop: Stop::synthetic(StopReason::ToolUse, "mock"),
            usage: Usage::default(),
        };
        assert_eq!(response.tool_calls().len(), 1);
    }

    #[test]
    fn test_content_block_tool_result_serde_roundtrip() {
        let block = ContentBlock::ToolResult {
            tool_use_id: "toolu_789".into(),
            content: "ok".into(),
            is_error: false,
        };
        let json = serde_json::to_string(&block).unwrap();
        assert!(json.contains("\"type\":\"tool_result\""));
        let roundtripped: ContentBlock = serde_json::from_str(&json).unwrap();
        assert_eq!(block, roundtripped);
    }

    #[test]
    fn test_content_block_tool_result_is_error_true() {
        let block = ContentBlock::ToolResult {
            tool_use_id: "t1".into(),
            content: "Error: not found".into(),
            is_error: true,
        };
        let json = serde_json::to_string(&block).unwrap();
        assert!(json.contains("\"is_error\":true"));
        let roundtripped: ContentBlock = serde_json::from_str(&json).unwrap();
        match roundtripped {
            ContentBlock::ToolResult { is_error, .. } => assert!(is_error),
            _ => panic!("expected ToolResult"),
        }
    }

    #[test]
    fn test_content_block_tool_result_default_is_error() {
        let json = r#"{"type":"tool_result","tool_use_id":"t1","content":"ok"}"#;
        let block: ContentBlock = serde_json::from_str(json).unwrap();
        match block {
            ContentBlock::ToolResult { is_error, .. } => assert!(!is_error),
            _ => panic!("expected ToolResult"),
        }
    }

    #[test]
    fn test_stop_reason_all_variants_serde() {
        for (variant, expected_str) in [
            (StopReason::EndTurn, "\"end_turn\""),
            (StopReason::MaxTokens, "\"max_tokens\""),
            (StopReason::StopSequence, "\"stop_sequence\""),
            (StopReason::ToolUse, "\"tool_use\""),
        ] {
            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, expected_str);
            let roundtripped: StopReason = serde_json::from_str(&json).unwrap();
            assert_eq!(variant, roundtripped);
        }
    }

    #[test]
    fn test_llm_response_text_returns_none_when_empty() {
        let response = LlmResponse {
            id: "msg_1".into(),
            model: "m".into(),
            content: vec![],
            stop: Stop::from_wire(StopReason::Unreported, "mock", None),
            usage: Usage::default(),
        };
        assert_eq!(response.text(), None);
        assert!(response.tool_calls().is_empty());
    }

    #[test]
    fn test_tool_definition_serde() {
        let tool = ToolDefinition {
            name: "read_file".into(),
            description: "Read a file from disk".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path"}
                },
                "required": ["path"]
            }),
        };
        let json = serde_json::to_string(&tool).unwrap();
        let roundtripped: ToolDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtripped.name, "read_file");
        assert_eq!(roundtripped.description, "Read a file from disk");
    }

    #[test]
    fn test_provider_error_display_messages() {
        use crate::error::ProviderError;

        let e = ProviderError::MissingAuth {
            provider: "anthropic".into(),
            env_hint: "ANTHROPIC_API_KEY".into(),
        };
        assert!(e.to_string().contains("ANTHROPIC_API_KEY"));
        assert!(e.to_string().contains("anthropic"));

        let e = ProviderError::api("anthropic", 401, "Unauthorized");
        let s = e.to_string();
        assert!(s.contains("401"));
        assert!(s.contains("Unauthorized"));

        let e = ProviderError::SseParse("bad utf8".into());
        assert!(e.to_string().contains("bad utf8"));

        let e = ProviderError::UnexpectedEndOfStream;
        assert!(!e.to_string().is_empty());
    }

    #[test]
    fn test_provider_error_from_serde_json() {
        use crate::error::ProviderError;
        let json_err = serde_json::from_str::<i32>("not-a-number").unwrap_err();
        let e = ProviderError::from(json_err);
        assert!(matches!(e, ProviderError::Json(_)));
    }

    fn test_response(content: Vec<ContentBlock>) -> LlmResponse {
        LlmResponse {
            id: "msg_1".into(),
            model: "m".into(),
            content,
            stop: Stop::from_wire(StopReason::Unreported, "mock", None),
            usage: Usage {
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                reasoning_tokens: 0,
            },
        }
    }

    #[test]
    fn reasoning_block_serde_round_trip() {
        let block = ContentBlock::Reasoning {
            text: Some("weighing options".into()),
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            raw: serde_json::json!({"type": "thinking", "thinking": "weighing options", "signature": "abc123"}),
        };
        let json = serde_json::to_value(&block).unwrap();
        assert_eq!(json["type"], "reasoning");
        let back: ContentBlock = serde_json::from_value(json).unwrap();
        assert_eq!(back, block);
    }

    #[test]
    fn reasoning_block_round_trips_with_empty_text() {
        // display:"omitted" returns thinking blocks whose text is empty; they must
        // survive the round trip so they can be echoed back unchanged.
        let block = ContentBlock::Reasoning {
            text: None,
            provider: "anthropic".into(),
            model: "claude-opus-4-8".into(),
            raw: serde_json::json!({"type": "thinking", "thinking": "", "signature": "sig"}),
        };
        let back: ContentBlock =
            serde_json::from_value(serde_json::to_value(&block).unwrap()).unwrap();
        assert_eq!(back, block);
    }

    #[test]
    fn unknown_block_type_keeps_its_payload() {
        let json = serde_json::json!({"type": "some_future_block", "payload": 1});
        let block: ContentBlock = serde_json::from_value(json.clone()).expect("must not error");
        assert_eq!(
            block,
            ContentBlock::Unknown {
                provider: None,
                raw: json
            }
        );
    }

    #[test]
    fn legacy_unknown_literal_still_deserializes() {
        let block: ContentBlock =
            serde_json::from_value(serde_json::json!({"type": "Unknown"})).unwrap();
        assert!(matches!(
            block,
            ContentBlock::Unknown { provider: None, .. }
        ));
    }

    #[test]
    fn unknown_and_fallback_round_trip() {
        for b in [
            ContentBlock::Unknown {
                provider: Some("anthropic".into()),
                raw: serde_json::json!({"type": "server_tool_use", "id": "srv_1"}),
            },
            ContentBlock::Fallback {
                from_model: "claude-opus-5-5".into(),
                to_model: "claude-opus-4-8".into(),
            },
        ] {
            let v = serde_json::to_value(&b).unwrap();
            assert_eq!(serde_json::from_value::<ContentBlock>(v).unwrap(), b);
        }
        let v = serde_json::to_value(ContentBlock::Fallback {
            from_model: "a".into(),
            to_model: "b".into(),
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type": "fallback", "from_model": "a", "to_model": "b"})
        );
    }

    #[test]
    fn known_blocks_still_round_trip() {
        for b in [
            ContentBlock::Text { text: "hi".into() },
            ContentBlock::ToolUse {
                id: "t1".into(),
                name: "read_file".into(),
                input: serde_json::json!({"p": 1}),
            },
            ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
            },
        ] {
            let v = serde_json::to_value(&b).unwrap();
            assert_eq!(serde_json::from_value::<ContentBlock>(v).unwrap(), b);
        }
    }

    #[test]
    fn legacy_shapes_with_defaults_still_parse() {
        let r: ContentBlock = serde_json::from_value(serde_json::json!({
            "type": "reasoning", "provider": "anthropic", "model": "m", "raw": {"type": "thinking"}
        }))
        .unwrap();
        assert!(matches!(r, ContentBlock::Reasoning { text: None, .. }));
        let t: ContentBlock = serde_json::from_value(serde_json::json!({
            "type": "tool_result", "tool_use_id": "t", "content": "c"
        }))
        .unwrap();
        assert!(matches!(
            t,
            ContentBlock::ToolResult {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn malformed_known_block_is_still_an_error() {
        // A known tag with a missing required field is corrupt, not unknown.
        assert!(
            serde_json::from_value::<ContentBlock>(serde_json::json!({"type": "text"})).is_err()
        );
    }

    #[test]
    fn reasoning_does_not_leak_into_text_or_tool_calls() {
        let resp = test_response(vec![
            ContentBlock::Reasoning {
                text: Some("hmm".into()),
                provider: "anthropic".into(),
                model: "m".into(),
                raw: serde_json::json!({}),
            },
            ContentBlock::Text {
                text: "answer".into(),
            },
        ]);
        assert_eq!(resp.text(), Some("answer"));
        assert!(resp.tool_calls().is_empty());
    }

    #[test]
    fn reasoning_text_concatenates_blocks_and_skips_textless() {
        let resp = test_response(vec![
            ContentBlock::Reasoning {
                text: Some("first".into()),
                provider: "anthropic".into(),
                model: "m".into(),
                raw: serde_json::json!({}),
            },
            ContentBlock::Reasoning {
                text: None, // redacted: opaque, nothing readable
                provider: "anthropic".into(),
                model: "m".into(),
                raw: serde_json::json!({}),
            },
            ContentBlock::Reasoning {
                text: Some("second".into()),
                provider: "anthropic".into(),
                model: "m".into(),
                raw: serde_json::json!({}),
            },
        ]);
        assert_eq!(resp.reasoning_text().as_deref(), Some("first\n\nsecond"));
    }

    #[test]
    fn reasoning_text_is_none_without_reasoning_blocks() {
        let resp = test_response(vec![ContentBlock::Text { text: "hi".into() }]);
        assert_eq!(resp.reasoning_text(), None);
    }
}

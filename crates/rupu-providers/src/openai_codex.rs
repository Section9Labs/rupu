use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest_middleware::ClientWithMiddleware;
use tracing::{debug, error, info, warn};

use crate::auth::{is_token_expired, save_provider_auth, AuthCredentials};
use crate::error::ProviderError;
use crate::sse::SseParser;
use crate::types::*;

const DEFAULT_API_URL: &str = "https://api.openai.com/v1/responses";
const CODEX_BACKEND_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Codex catalog protocol baseline, verified against the released Codex 0.166.0
/// client and the live endpoint on 2026-11-06. The server filters models by
/// `minimal_client_version`: the old 0.50.0 value returned an empty catalog
/// even for a valid login. This is protocol compatibility, not Rupu's version,
/// and does not require a Codex installation on the control-plane host.
/// https://github.com/openai/codex/blob/rust-v0.166.0/codex-rs/codex-api/src/endpoint/models.rs
const CODEX_MODELS_CLIENT_VERSION: &str = "0.166.0";

fn codex_models_url(responses_url: &str) -> String {
    format!(
        "{}?client_version={CODEX_MODELS_CLIENT_VERSION}",
        responses_url.replace("/responses", "/models")
    )
}
/// Bound on the API-key path's first attempt (the chatgpt.com catalog), so
/// a hanging catalog still leaves the ids-only `/v1/models` fallback time to
/// run inside the caller's overall listing timeout (10s, spec §3).
const CODEX_CATALOG_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Netflow-instrumented client bound to `sink`. No run context is
/// available at construction — stamped
/// `FlowCtx::system(Origin::Provider("openai"))`. `with_tuning` (the
/// path every factory-built client goes through) rebuilds this with the
/// configured timeout via `client_with`, reusing the same sink.
///
/// Fallible rather than panicking: `client_with`'s only failure mode is
/// `builder.build()` (TLS backend / resolver init), an environment
/// condition a long-lived daemon (`rupu cp serve`) can genuinely hit per
/// run. `new` already returns `Result`, so this propagates via `?`
/// instead of aborting the process.
fn codex_http_client(
    sink: Arc<dyn rupu_netflow::FlowSink>,
) -> Result<ClientWithMiddleware, ProviderError> {
    let ctx = rupu_netflow::FlowCtx::system(rupu_netflow::Origin::Provider("openai".into()));
    Ok(rupu_netflow::http::shared_client(
        ctx,
        rupu_netflow::http::Transport::default(),
        sink,
    )?)
}

/// OpenAI's Responses API enforces `^[a-zA-Z0-9_-]+$` on tool names
/// and rejects the request with HTTP 400 when any tool's name
/// contains a disallowed character. The MCP catalog uses dotted
/// names like `scm.repos.list_owned`, so we encode every `.` as
/// `__dot__` (a token no real tool name uses) on the way out and
/// decode it on the way back. The escape is reversible so the rest
/// of the agent runtime keeps using canonical (dotted) names.
const TOOL_NAME_DOT_ESCAPE: &str = "__dot__";

/// Canonical tag for the OpenAI Responses API wire format.
///
/// Deliberately distinct from `openai_wire`'s `openai_chat`: chat-completions
/// and Responses are different wire formats, and a reasoning payload from one
/// must never be echoed to the other.
pub(crate) const PROVIDER_TAG: &str = "openai_responses";

/// Concatenate the `summary_text` entries of any reasoning items in an
/// `output` array. Display only — `raw` is what goes back on the wire.
///
/// A reasoning item with an empty `summary` yields nothing here but is still
/// captured: an opaque `encrypted_content` blob is unreadable yet still
/// echo-able, and dropping it would break reasoning↔function_call pairing.
fn summary_text_from_output(items: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for item in items {
        if item["type"].as_str() != Some("reasoning") {
            continue;
        }
        let Some(summary) = item.get("summary").and_then(|s| s.as_array()) else {
            continue;
        };
        for entry in summary {
            if let Some(text) = entry.get("text").and_then(|t| t.as_str()) {
                out.push_str(text);
            }
        }
    }
    out
}

/// Build the verbatim-replay reasoning block for an assistant turn, if the
/// turn produced any output items at all.
///
/// The whole `output` array is stored — not just reasoning items — because the
/// Responses API 400s in BOTH directions on a broken pairing (`"Item 'rs_...'
/// was provided without its required following item"` and `"'function_call'
/// was provided without its required 'reasoning' item"`) and the adjacency rule
/// is undocumented. Replaying exactly what the server emitted, in order, with
/// IDs intact, is the only recipe known to work.
fn reasoning_block_from_output(
    raw_output: Vec<serde_json::Value>,
    model: &str,
    fallback_text: &str,
) -> Option<ContentBlock> {
    if raw_output.is_empty() {
        return None;
    }
    let mut summary = summary_text_from_output(&raw_output);
    if summary.is_empty() {
        // Streamed turns can carry the summary only on the deltas.
        summary.push_str(fallback_text);
    }
    Some(ContentBlock::Reasoning {
        text: if summary.is_empty() {
            None
        } else {
            Some(summary)
        },
        provider: PROVIDER_TAG.to_string(),
        model: model.to_string(),
        raw: serde_json::json!({ "output": raw_output }),
    })
}

/// Whether `model` is a reasoning model — the only kind that accepts the
/// Responses API's `reasoning` object or `include:
/// ["reasoning.encrypted_content"]`.
///
/// Non-reasoning models are a supported and in fact DEFAULT configuration on
/// this provider: `model_tier.rs` names `gpt-4.1` / `gpt-4.1-mini` as
/// `ProviderId::OpenaiCodex`'s default and fast models. Sending either
/// parameter to one is a hard `400 unsupported_parameter` ("'reasoning.summary'
/// is not supported with this model"), so the gate is fail-closed: emit nothing
/// unless the model is known to support it.
///
/// The `gpt-5` prefix is the same signal `build_request_body` already uses to
/// decide `max_output_tokens`; the o-series is added on top. Deliberately NOT
/// shared with that check — o-series models do accept `max_output_tokens`, so
/// reusing this helper there would change its behavior.
pub fn model_supports_reasoning(model: &str) -> bool {
    if model.starts_with("gpt-5") || model.starts_with("gpt-6") {
        return true;
    }
    // o-series (o1, o3, o4-mini, …): an `o` followed by a digit.
    let mut chars = model.chars();
    chars.next() == Some('o') && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// Whether `model` takes the Responses API's `prompt_cache_options`, which
/// the API reference documents as "Supported for `gpt-5.6` and later
/// models" (<https://developers.openai.com/api/reference/resources/responses/methods/create>).
/// Fail-closed: only a `gpt-<major>[.<minor>]…` name at 5.6 or above counts;
/// any other name (o-series, `gpt-daybreak-*`, an unparseable one) does not.
pub fn model_supports_prompt_cache_options(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("gpt-") else {
        return false;
    };
    let digits = |s: &str| -> Option<(u32, usize)> {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        Some((s.get(..n)?.parse().ok()?, n))
    };
    let Some((major, n)) = digits(rest) else {
        return false;
    };
    let minor = match rest[n..].strip_prefix('.') {
        Some(after) => match digits(after) {
            Some((minor, _)) => minor,
            None => return false,
        },
        None => 0,
    };
    (major, minor) >= (5, 6)
}

/// Whether `api_url` is the platform Responses endpoint (`POST
/// /v1/responses`), the route the API reference documents — not the
/// ChatGPT-OAuth Codex backend (`/backend-api/codex/responses`), whose
/// parameters OpenAI does not document.
fn is_platform_responses_url(api_url: &str) -> bool {
    api_url.ends_with("/v1/responses") && !api_url.contains("/backend-api/codex/")
}

fn sanitize_openai_tool_name(name: &str) -> String {
    name.replace('.', TOOL_NAME_DOT_ESCAPE)
}

fn desanitize_openai_tool_name(name: &str) -> String {
    name.replace(TOOL_NAME_DOT_ESCAPE, ".")
}

fn normalize_function_call_output(content: &str) -> String {
    if content.is_empty() {
        "[tool completed with no textual output]".to_string()
    } else {
        content.to_string()
    }
}

/// OpenAI Codex client using the Responses API.
/// Translates LlmRequest/LlmResponse to/from OpenAI's Responses API format.
pub struct OpenAiCodexClient {
    client: ClientWithMiddleware,
    /// The exact sink `client` was bound to, so `with_tuning`'s rebuild
    /// keeps using the same run's sink. See `AnthropicClient`'s `sink`.
    sink: Arc<dyn rupu_netflow::FlowSink>,
    access_token: String,
    refresh_token: String,
    expires_ms: u64,
    account_id: String,
    api_url: String,
    auth_json_path: Option<PathBuf>,
    credential_store: Option<std::sync::Arc<dyn crate::credential_source::CredentialSource>>,
    /// `[providers.openai].org_id` — sent as `OpenAI-Organization` on the
    /// platform API (ISSUES.md I-12).
    org_id: Option<String>,
    chatgpt_models_url: String,
    /// [`CODEX_CATALOG_ATTEMPT_TIMEOUT`]; tests shorten it.
    catalog_attempt_timeout: std::time::Duration,
    /// The OAuth token endpoint ([`OPENAI_TOKEN_URL`]; tests point it at a
    /// mock).
    token_url: String,
    /// A token refresh this client started and is (or was) waiting for. Kept
    /// across a dropped call so the next call adopts it instead of starting
    /// a second refresh with the rotated-out refresh token.
    pending_refresh: Option<tokio::task::JoinHandle<Result<RefreshedOpenAiToken, ProviderError>>>,
    /// The credential store's refresher (rupu-auth's `KeychainResolver`):
    /// when set, token refreshes go through it — under the store's
    /// cross-process lock, persisted — instead of this client's own token
    /// request, whose rotation would otherwise live only in memory.
    oauth_refresher: Option<Arc<dyn crate::credential_writes::OAuthRefresher>>,
    /// The API refused `prompt_cache_options` with a 400 naming it: never
    /// send it again from this client ([`ProviderError::CacheOptionsUnavailable`]).
    cache_options_disabled: bool,
}

/// The `OpenAI-Organization` header value for a request to `api_url`, if any.
///
/// Only the platform API (`api.openai.com/v1/responses`) is organization-scoped.
/// ChatGPT-subscription traffic goes to `/backend-api/codex/responses` and is
/// scoped by `chatgpt-account-id`; an org header there is meaningless, so a
/// user who set `org_id` for their API-key account does not accidentally send
/// it on their SSO account. Blank/whitespace values are treated as unset.
pub fn organization_header(api_url: &str, org_id: Option<&str>) -> Option<String> {
    let org = org_id?.trim();
    if org.is_empty() || api_url.contains("/backend-api/codex/") {
        return None;
    }
    Some(org.to_string())
}

impl OpenAiCodexClient {
    /// Create from resolved AuthCredentials.
    ///
    /// `sink` is the run's netflow sink; there is no process-global
    /// fallback.
    pub fn new(
        creds: AuthCredentials,
        auth_json_path: Option<PathBuf>,
        sink: Arc<dyn rupu_netflow::FlowSink>,
    ) -> Result<Self, ProviderError> {
        match creds {
            AuthCredentials::OAuth {
                access,
                refresh,
                expires,
                extra,
            } => {
                let account_id = account_id_of(&access, &extra).unwrap_or_default();

                // OAuth tokens from ChatGPT use the backend URL; allow override via extra
                let api_url = extra
                    .get("api_url")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| {
                        // If account_id present, this is a ChatGPT OAuth token → use backend URL
                        if !account_id.is_empty() {
                            CODEX_BACKEND_URL.to_string()
                        } else {
                            DEFAULT_API_URL.to_string()
                        }
                    });

                Ok(Self {
                    client: codex_http_client(sink.clone())?,
                    sink,
                    access_token: access,
                    refresh_token: refresh,
                    expires_ms: expires,
                    account_id,
                    api_url,
                    auth_json_path,
                    credential_store: None,
                    org_id: None,
                    chatgpt_models_url: codex_models_url(CODEX_BACKEND_URL),
                    catalog_attempt_timeout: CODEX_CATALOG_ATTEMPT_TIMEOUT,
                    token_url: OPENAI_TOKEN_URL.to_string(),
                    pending_refresh: None,
                    oauth_refresher: None,
                    cache_options_disabled: false,
                })
            }
            AuthCredentials::ApiKey { key } => Ok(Self {
                client: codex_http_client(sink.clone())?,
                sink,
                access_token: key,
                refresh_token: String::new(),
                expires_ms: 0,
                account_id: String::new(),
                api_url: DEFAULT_API_URL.to_string(),
                auth_json_path,
                credential_store: None,
                org_id: None,
                chatgpt_models_url: codex_models_url(CODEX_BACKEND_URL),
                catalog_attempt_timeout: CODEX_CATALOG_ATTEMPT_TIMEOUT,
                token_url: OPENAI_TOKEN_URL.to_string(),
                pending_refresh: None,
                oauth_refresher: None,
                cache_options_disabled: false,
            }),
        }
    }

    /// Apply `[providers.openai]` tuning: an HTTP client honoring
    /// `timeout_ms` (I-9) and the `org_id` organization scope (I-12).
    pub fn with_tuning(mut self, tuning: &crate::tuning::ProviderTuning) -> Self {
        let ctx = rupu_netflow::FlowCtx::system(rupu_netflow::Origin::Provider("openai".into()));
        if let Ok(client) =
            rupu_netflow::http::shared_client(ctx, tuning.transport(), self.sink.clone())
        {
            self.client = client;
        }
        self.org_id = tuning.org_id.clone();
        self
    }

    /// Non-streaming send. Uses streaming internally because the OpenAI
    /// Set the credential store for persisting refreshed tokens.
    pub fn set_credential_store(
        &mut self,
        store: std::sync::Arc<dyn crate::credential_source::CredentialSource>,
    ) {
        self.credential_store = Some(store);
    }

    /// Responses API backend requires `stream: true` for all requests.
    pub async fn send(&mut self, request: &LlmRequest) -> Result<LlmResponse, ProviderError> {
        self.stream(request, &mut |_| {}).await
    }

    /// Streaming send with SSE.
    pub async fn stream(
        &mut self,
        request: &LlmRequest,
        on_event: &mut (impl FnMut(StreamEvent) + Send + ?Sized),
    ) -> Result<LlmResponse, ProviderError> {
        self.ensure_valid_token().await?;
        let body = self.build_request_body(request, true);

        let response = self
            .client
            .post(&self.api_url)
            .headers(self.build_headers()?)
            .json(&body)
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let text = response.text().await.unwrap_or_default();
            return Err(self.non_success_error(request, status, &headers, text));
        }

        let mut parser = SseParser::new();
        let mut acc = ResponseAccumulator::new();
        let mut bytes_stream = response.bytes_stream();

        use futures_util::StreamExt;
        while let Some(chunk) = bytes_stream.next().await {
            let chunk = chunk.map_err(|e| ProviderError::Http(e.to_string()))?;
            let events = parser.feed(&chunk)?;
            for event in events {
                self.process_sse_event(&event, &mut acc, on_event)?;
            }
        }

        acc.into_response()
    }

    /// Whether a request goes out with `prompt_cache_options: {"mode":
    /// "explicit"}`: a call that asks for no prompt cache
    /// (`disable_prompt_cache`, the compaction summariser's), on the platform
    /// route, for a model documented to take it, unless the API refused it
    /// earlier.
    fn sends_explicit_cache_mode(&self, request: &LlmRequest) -> bool {
        request.disable_prompt_cache
            && !self.cache_options_disabled
            && is_platform_responses_url(&self.api_url)
            && model_supports_prompt_cache_options(&request.model)
    }

    /// The error for a non-success response. A 400 naming
    /// `prompt_cache_options` on a request that carried it means this
    /// account, model or gateway refuses it: stop sending it for the rest of
    /// this client's life and report
    /// [`ProviderError::CacheOptionsUnavailable`] for the summariser to
    /// retry on. Anything else is the plain API error.
    fn non_success_error(
        &mut self,
        request: &LlmRequest,
        status: u16,
        headers: &reqwest::header::HeaderMap,
        body: String,
    ) -> ProviderError {
        if status == 400
            && self.sends_explicit_cache_mode(request)
            && body.contains("prompt_cache_options")
        {
            warn!(
                model = request.model.as_str(),
                "400 naming `prompt_cache_options`; no longer sending it"
            );
            self.cache_options_disabled = true;
            ProviderError::CacheOptionsUnavailable { message: body }
        } else {
            crate::error::api_error_from_response("openai-codex", status, headers, &body)
        }
    }

    fn build_headers(&self) -> Result<reqwest::header::HeaderMap, ProviderError> {
        let mut headers = reqwest::header::HeaderMap::new();
        let auth_val = format!("Bearer {}", self.access_token)
            .parse()
            .map_err(|_| {
                ProviderError::AuthConfig("access token contains invalid header characters".into())
            })?;
        headers.insert(reqwest::header::AUTHORIZATION, auth_val);
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        headers.insert(
            reqwest::header::ACCEPT,
            "text/event-stream".parse().unwrap(),
        );
        if !self.account_id.is_empty() {
            if let Ok(val) = self.account_id.parse() {
                headers.insert("chatgpt-account-id", val);
            } else {
                warn!(account_id = %self.account_id, "invalid account_id, omitting header");
            }
        }
        if let Some(org) = organization_header(&self.api_url, self.org_id.as_deref()) {
            match org.parse() {
                Ok(val) => {
                    headers.insert("OpenAI-Organization", val);
                }
                Err(_) => warn!(org_id = %org, "invalid org_id, omitting OpenAI-Organization"),
            }
        }
        headers.insert("OpenAI-Beta", "responses=experimental".parse().unwrap());
        headers.insert("originator", "phi".parse().unwrap());
        Ok(headers)
    }

    fn build_request_body(&self, request: &LlmRequest, stream: bool) -> serde_json::Value {
        let mut input = Vec::new();

        for msg in &request.messages {
            let role = match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };

            // Replay the server's own output items verbatim. This is what keeps
            // a reasoning item adjacent to its function_call with IDs intact —
            // the Responses API 400s in BOTH directions on a broken pairing
            // ("Item 'rs_...' of type 'reasoning' was provided without its
            // required following item." and the inverse), and the adjacency rule
            // is undocumented, so replaying exactly what arrived is the only
            // recipe known to work.
            //
            // Gate on the provider tag only, never the model: a chat-completions
            // (`openai_chat`) or Anthropic payload is a different wire format
            // and must never be replayed here.
            //
            // Find the tag-matched block first without extracting `output`, so
            // the empty-array and unusable-raw cases stay distinguishable for
            // diagnostics.
            let mut replay_blocks = msg.content.iter().filter_map(|b| match b {
                ContentBlock::Reasoning { provider, raw, .. } if provider == PROVIDER_TAG => {
                    Some(raw)
                }
                _ => None,
            });
            let replay_raw = replay_blocks.next();
            // Parse inserts exactly one tag-matched block per turn, so a second
            // one means the turn was assembled by something else and we'd be
            // dropping wire items on the floor. Unreachable today; log rather
            // than drop silently, consistent with the unusable-raw paths below.
            let extra_replay_blocks = replay_blocks.count();
            if extra_replay_blocks > 0 {
                debug!(
                    extra = extra_replay_blocks,
                    "openai_responses turn carried more than one {PROVIDER_TAG:?} replay block; \
                     replaying the first and ignoring the rest"
                );
            }
            if let Some(raw) = replay_raw {
                match raw.get("output").and_then(|o| o.as_array()) {
                    Some(items) if !items.is_empty() => {
                        // `input` is a flat item list across the whole
                        // conversation, so the items go in as-is, in order.
                        //
                        // INVARIANT: a replayed `function_call` carries the
                        // server's raw `call_id`, but its matching
                        // `function_call_output` is still built below via
                        // `normalize_tool_call_id(tool_use_id)`. The two agree
                        // only while `call_id.len() <= 64` — normalize is the
                        // identity below that. Server `call_id`s are ~30 chars,
                        // so this holds today. If OpenAI ever emitted a longer
                        // one, the replayed call and its output would reference
                        // different ids and the request would 400 with "No tool
                        // output found for function call ...". Fixing it means
                        // normalizing the replayed item's `call_id` too, not
                        // un-normalizing the output.
                        input.extend(items.iter().cloned());
                        // Skip the rebuild for this turn: re-emitting the
                        // ToolUse blocks would duplicate the function_call.
                        continue;
                    }
                    Some(_) => {
                        debug!("openai_responses replay block had empty output; rebuilding from blocks");
                    }
                    None => {
                        debug!(
                            "openai_responses replay block tagged {PROVIDER_TAG:?} had unusable raw \
                             (missing or non-array \"output\"); rebuilding from blocks — a \
                             function_call may be sent without its required reasoning item and \
                             OpenAI will hard-400"
                        );
                    }
                }
            }

            // OpenAI Responses API: text goes in role messages, but
            // function_call and function_call_output are top-level input items
            let mut text_content: Vec<serde_json::Value> = Vec::new();

            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        let content_type = if msg.role == Role::User {
                            "input_text"
                        } else {
                            "output_text"
                        };
                        text_content.push(serde_json::json!({"type": content_type, "text": text}));
                    }
                    ContentBlock::ToolUse {
                        id,
                        name,
                        input: tool_input,
                    } => {
                        // Flush any pending text content first
                        if !text_content.is_empty() {
                            input.push(serde_json::json!({"role": role, "content": text_content}));
                            text_content = Vec::new();
                        }
                        // function_call is a top-level input item
                        input.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": normalize_tool_call_id(id),
                            "name": sanitize_openai_tool_name(name),
                            "arguments": tool_input.to_string(),
                        }));
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        // Flush any pending text content first
                        if !text_content.is_empty() {
                            input.push(serde_json::json!({"role": role, "content": text_content}));
                            text_content = Vec::new();
                        }
                        // function_call_output is a top-level input item
                        input.push(serde_json::json!({
                            "type": "function_call_output",
                            "call_id": normalize_tool_call_id(tool_use_id),
                            "output": normalize_function_call_output(content),
                        }));
                    }
                    // Either already consumed by the verbatim replay above, or a
                    // foreign provider's block, which is deliberately ignored.
                    ContentBlock::Reasoning { .. } => {}
                    ContentBlock::Unknown { .. } | ContentBlock::Fallback { .. } => {}
                }
            }

            // Flush remaining text content
            if !text_content.is_empty() {
                input.push(serde_json::json!({"role": role, "content": text_content}));
            }
        }

        let mut body = serde_json::json!({
            "model": request.model,
            "store": false,
            "stream": stream,
            "input": input,
            "tool_choice": "auto",
            "parallel_tool_calls": true,
        });

        // max_output_tokens is not supported by all models (e.g., gpt-5.x);
        // unset means the model's own max (spec 2026-09-30 §6.3).
        if let Some(n) = request.max_tokens {
            if !request.model.starts_with("gpt-5") {
                body["max_output_tokens"] = serde_json::json!(n);
            }
        }

        if let Some(system) = &request.system {
            body["instructions"] = serde_json::json!(system);
        }

        if !request.tools.is_empty() {
            let tools: Vec<serde_json::Value> = request
                .tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "name": sanitize_openai_tool_name(&t.name),
                        "description": t.description,
                        "parameters": t.input_schema,
                    })
                })
                .collect();
            body["tools"] = serde_json::json!(tools);
        }

        // Reasoning parameters go only to reasoning models. A non-reasoning
        // model (gpt-4.1 & co — this provider's DEFAULT tier) hard-400s on
        // either key regardless of what the agent asked for, so the gate is on
        // the model, not on `thinking`.
        if model_supports_reasoning(&request.model) {
            // `summary: "auto"` is the analogue of Anthropic's
            // display:"summarized" — without it `summary` comes back empty and
            // the transcript has nothing readable. Not conditional on an
            // explicit effort: reasoning capture must still happen on the
            // `Auto` / unset paths (which the runner and step factory actually
            // use), and those deliberately send no `effort` at all.
            //
            // NOTE: OpenAI may require organization verification before
            // summaries are available on its latest reasoning models.
            body["reasoning"] = serde_json::json!({ "summary": "auto" });

            // `include: ["reasoning.encrypted_content"]` is now legacy
            // (stateless mode returns encrypted_content by default) but is
            // still accepted, and openai/codex sends it — keep it for
            // Azure/proxy backends that haven't adopted the new default.
            body["include"] = serde_json::json!(["reasoning.encrypted_content"]);

            // Reasoning effort for o-series and GPT-5.x. `Auto` omits the
            // field so the server picks; OpenAI doesn't accept "auto" as a
            // value but treats absence as adaptive.
            if let Some(level) = &request.thinking {
                if let Some(e) = level.openai_effort_str() {
                    body["reasoning"]["effort"] = serde_json::json!(e);
                }
            }
        }

        // Cross-provider `output_format` mapping for OpenAI's
        // Responses API. We only know how to express the JSON
        // variant — `text` is the implicit default and emitting it
        // explicitly adds no value (and could conflict if OpenAI
        // ever introduces a stricter "free-form text" mode).
        if let Some(crate::types::OutputFormat::Json) = request.output_format {
            body["text"] = serde_json::json!({ "format": { "type": "json_object" } });
        }

        // OpenAI Daybreak access program (Responses API). When the run pins a
        // `cyber:` program, select it for this request. The org/project must
        // already be approved; a mismatched value for the model returns
        // `invalid_access_program`, which surfaces as a normal API error.
        if let Some(program) = request.openai_cyber_access {
            body["access_programs"] = serde_json::json!({ "cyber": program.as_wire() });
        }

        // `request.disable_prompt_cache` (the compaction summariser's call:
        // a one-off prefix nothing will read back). On gpt-5.6 and later a
        // cache write bills at 1.25x input, and the default `implicit` mode
        // places a breakpoint at the end of the latest message, so the call
        // would pay for a write. The Responses API reference documents
        // `prompt_cache_options.mode` `"explicit"`: "OpenAI does not create
        // an implicit breakpoint and writes up to the latest four explicit
        // breakpoints. If there are no explicit breakpoints, the request does
        // not use prompt caching." — and this body places none
        // (<https://developers.openai.com/api/reference/resources/responses/methods/create>,
        // <https://developers.openai.com/api/docs/guides/prompt-caching>).
        // Sent only where documented: the platform route (`POST
        // /v1/responses`) and a gpt-5.6+ model. The ChatGPT-OAuth Codex
        // backend gets nothing: OpenAI documents no parameters for it.
        if self.sends_explicit_cache_mode(request) {
            body["prompt_cache_options"] = serde_json::json!({ "mode": "explicit" });
        }

        body
    }

    fn process_sse_event(
        &self,
        event: &crate::sse::SseEvent,
        acc: &mut ResponseAccumulator,
        on_event: &mut (impl FnMut(StreamEvent) + ?Sized),
    ) -> Result<(), ProviderError> {
        // OpenAI SSE: bare data: lines → event_type defaults to "message"
        if event.data == "[DONE]" {
            return Ok(());
        }

        let data: serde_json::Value = serde_json::from_str(&event.data)?;
        let event_type = data["type"].as_str().unwrap_or("");

        match event_type {
            "response.created" => {
                if let Some(resp) = data.get("response") {
                    acc.id = resp["id"].as_str().unwrap_or("").to_string();
                    acc.model = resp["model"].as_str().unwrap_or("").to_string();
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = data["delta"].as_str() {
                    acc.text.push_str(delta);
                    on_event(StreamEvent::TextDelta(delta.to_string()));
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = data["delta"].as_str() {
                    acc.current_tool_input.push_str(delta);
                    on_event(StreamEvent::InputJsonDelta(delta.to_string()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = data.get("item") {
                    if item["type"].as_str() == Some("function_call") {
                        let name = desanitize_openai_tool_name(item["name"].as_str().unwrap_or(""));
                        let call_id = item["call_id"].as_str().unwrap_or("").to_string();
                        acc.current_tool_name = Some(name.clone());
                        acc.current_tool_id = Some(call_id.clone());
                        acc.current_tool_input.clear();
                        on_event(StreamEvent::ToolUseStart { id: call_id, name });
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = data["delta"].as_str() {
                    acc.reasoning_summary.push_str(delta);
                    on_event(StreamEvent::ReasoningDelta(delta.to_string()));
                }
            }
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    // Capture every item type verbatim. `encrypted_content`
                    // arrives here on the reasoning item — not on the text
                    // deltas — so filtering to `function_call` (as this arm
                    // used to) dropped it entirely.
                    acc.raw_output.push(item.clone());

                    if item["type"].as_str() == Some("function_call") {
                        // Finalize the tool call. When its
                        // `output_item.added` was missed, the done item's
                        // own `call_id`/`name` name it instead.
                        let id = acc
                            .current_tool_id
                            .take()
                            .unwrap_or_else(|| item["call_id"].as_str().unwrap_or("").to_string());
                        let name = acc.current_tool_name.take().unwrap_or_else(|| {
                            desanitize_openai_tool_name(item["name"].as_str().unwrap_or(""))
                        });
                        // A zero-argument call may stream no argument deltas:
                        // fall back to the done item's own `arguments`, then
                        // to an empty object (as the Anthropic path does).
                        let streamed = std::mem::take(&mut acc.current_tool_input);
                        let arguments = if streamed.trim().is_empty() {
                            item["arguments"].as_str().unwrap_or("")
                        } else {
                            streamed.as_str()
                        };
                        match tool_call_block(id, name, arguments) {
                            Ok(block) => acc.content_blocks.push(block),
                            // Overwrites an earlier bad tool on purpose, as
                            // the Anthropic accumulator does: one record is
                            // enough to name the failure.
                            Err(bad) => acc.bad_tool = Some(bad),
                        }
                    }
                    if let Some(parts) = item
                        .get("content")
                        .filter(|_| item["type"].as_str() == Some("message"))
                        .and_then(|c| c.as_array())
                    {
                        if let Some(text) = refusal_in_parts(parts) {
                            acc.refusal = text;
                        }
                    }
                }
            }
            "response.refusal.delta" => {
                // A refusal is not answer text: it is buffered for the stop
                // and never reaches `on_event` as a `TextDelta`.
                if let Some(delta) = data["delta"].as_str() {
                    acc.refusal.push_str(delta);
                }
            }
            "response.refusal.done" => {
                if let Some(text) = data["refusal"].as_str() {
                    acc.refusal = text.to_string();
                }
            }
            "response.completed" | "response.incomplete" => {
                acc.terminal_seen = true;
                let incomplete_event = event_type == "response.incomplete";
                if let Some(resp) = data.get("response") {
                    absorb_terminal_response(acc, resp, on_event);
                    acc.stop = Some(responses_stop(
                        resp,
                        incomplete_event,
                        has_function_call(resp, &acc.content_blocks),
                    ));
                } else if incomplete_event {
                    // The event itself says the reply is incomplete even
                    // though it carries no reason.
                    acc.stop = Some(Stop::from_wire(
                        StopReason::Incomplete,
                        "openai-codex",
                        Some("incomplete"),
                    ));
                }
            }
            "response.failed" => {
                let error = data
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .filter(|e| !e.is_null())
                    .cloned()
                    .unwrap_or_else(
                        || serde_json::json!({"message": "response failed (no details)"}),
                    );
                return Err(ProviderError::Reply(Box::new(
                    crate::reply_error::parse_error_value(
                        "openai-codex",
                        crate::reply_error::ErrorOrigin::Stream,
                        &error,
                    ),
                )));
            }
            "error" => {
                return Err(ProviderError::Reply(Box::new(
                    crate::reply_error::parse_error_value(
                        "openai-codex",
                        crate::reply_error::ErrorOrigin::Stream,
                        &data,
                    ),
                )));
            }
            _ => {
                debug!(event_type, "ignoring OpenAI SSE event");
            }
        }

        Ok(())
    }

    /// Hand token refreshes to the credential store's refresher (see the
    /// `oauth_refresher` field). `None` keeps the client's own refresh.
    pub fn with_oauth_refresher(
        mut self,
        refresher: Option<Arc<dyn crate::credential_writes::OAuthRefresher>>,
    ) -> Self {
        self.oauth_refresher = refresher;
        self
    }

    /// Cancel-safe. OpenAI rotates the refresh token, so the refresh and its
    /// persistence run as their own task (tracked by
    /// [`crate::credential_writes`], which the binary drains before exit —
    /// once per refresh: through a refresher, the refresher's own task is
    /// the tracked one): a caller dropped mid-flight (a pause, a listing
    /// timeout) only stops waiting. The task's handle stays on the client, so the next call
    /// adopts the refresh in flight (or its finished result) instead of
    /// starting a second one with the rotated-out refresh token.
    async fn ensure_valid_token(&mut self) -> Result<(), ProviderError> {
        // Two rounds at most: an adopted refresh is checked like any other
        // token — one that finished long ago on an idle client can itself
        // be expired already, and is then refreshed once more.
        for _ in 0..2 {
            if self.pending_refresh.is_none() {
                if self.refresh_token.is_empty() || !is_token_expired(self.expires_ms) {
                    return Ok(());
                }
                self.pending_refresh = Some(match self.oauth_refresher.clone() {
                    Some(refresher) => {
                        let stale = AuthCredentials::OAuth {
                            access: self.access_token.clone(),
                            refresh: self.refresh_token.clone(),
                            expires: self.expires_ms,
                            extra: HashMap::new(),
                        };
                        let account_id = self.account_id.clone();
                        // Not tracked here: the refresher's own
                        // refresh-and-persist task is the tracked write
                        // (one refresh, one count); this task only waits
                        // on it and reshapes the result.
                        tokio::spawn(async move {
                            refreshed_openai_token(refresher.refresh(stale).await?, account_id)
                        })
                    }
                    None => crate::credential_writes::spawn(refresh_and_persist_openai_token(
                        self.client.clone(),
                        self.token_url.clone(),
                        self.refresh_token.clone(),
                        self.account_id.clone(),
                        self.credential_store.clone(),
                        self.auth_json_path.clone(),
                    )),
                });
            }
            let Some(job) = self.pending_refresh.as_mut() else {
                return Ok(());
            };
            // A cancellation point: dropped here, the handle stays on `self`.
            let finished = job.await;
            self.pending_refresh = None;
            let refreshed = finished.map_err(|e| {
                ProviderError::TokenRefreshFailed(format!("token refresh task failed: {e}"))
            })??;
            self.access_token = refreshed.access_token;
            self.refresh_token = refreshed.refresh_token;
            self.expires_ms = refreshed.expires_ms;
            self.account_id = refreshed.account_id;
        }
        Ok(())
    }

    async fn get_models_json(&self, url: &str) -> Result<serde_json::Value, ProviderError> {
        let mut req = self
            .client
            .get(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.access_token),
            )
            .header(reqwest::header::ACCEPT, "application/json");
        if !self.account_id.is_empty() {
            req = req.header("chatgpt-account-id", &self.account_id);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(crate::error::api_error_from_response(
                "openai-codex",
                status.as_u16(),
                &headers,
                &text,
            ));
        }
        let body = resp
            .text()
            .await
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        crate::error::parse_listing_json("openai_codex", &body)
    }
}

#[async_trait::async_trait]
impl crate::provider::LlmProvider for OpenAiCodexClient {
    async fn send(&mut self, request: &LlmRequest) -> Result<LlmResponse, ProviderError> {
        OpenAiCodexClient::send(self, request).await
    }

    async fn stream(
        &mut self,
        request: &LlmRequest,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<LlmResponse, ProviderError> {
        OpenAiCodexClient::stream(self, request, on_event).await
    }

    fn default_model(&self) -> &str {
        "gpt-5.4"
    }

    fn provider_id(&self) -> crate::provider_id::ProviderId {
        crate::provider_id::ProviderId::OpenaiCodex
    }

    async fn list_models(&self) -> Vec<crate::model_pool::ModelInfo> {
        // Two backends, two listing-endpoint shapes:
        // - api-key path: `https://api.openai.com/v1/responses` →
        //   strip `/v1/responses`, append `/v1/models`. Standard
        //   OpenAI listing endpoint, returns `{ "data": [...] }`.
        // - ChatGPT OAuth path: `https://chatgpt.com/backend-api/
        //   codex/responses` → swap `/responses` for `/models`. The
        //   chatgpt.com backend doesn't expose `/v1/models`; the
        //   Codex CLI uses the per-product `/codex/models` route.
        // ChatGPT-backend URLs end in `/backend-api/codex/responses`;
        // standard OpenAI URLs end in `/v1/responses`. Distinguish by
        // path suffix, not host — that way tests with localhost mocks
        // hit the same branch as the chatgpt.com production URL.
        let url = if self.api_url.contains("/backend-api/codex/responses") {
            // The version is a compatibility gate, not a presence-only
            // parameter. Share it with fetch_models and the API-key attempt.
            codex_models_url(&self.api_url)
        } else {
            let base = self
                .api_url
                .trim_end_matches("/v1/responses")
                .trim_end_matches('/');
            format!("{base}/v1/models")
        };
        let mut req = self.client.get(&url).header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", self.access_token),
        );
        // ChatGPT backend requires the chatgpt-account-id header on
        // every request; without it /models returns 401 even with a
        // valid bearer token.
        if !self.account_id.is_empty() {
            req = req.header("chatgpt-account-id", &self.account_id);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, url = %url, "openai list_models: HTTP error");
                return Vec::new();
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let body_preview = resp
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>();
            tracing::warn!(
                status = status.as_u16(),
                url = %url,
                body = %body_preview,
                "openai list_models: non-2xx response",
            );
            return Vec::new();
        }
        // Read the body as text first so a parse failure can log a
        // preview — without that we just see "error decoding response
        // body" with no clue about the actual shape, which is the
        // exact debugging story we hit shipping #62.
        let body_text = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "openai list_models: read body failed");
                return Vec::new();
            }
        };
        let parsed: serde_json::Value = match serde_json::from_str(&body_text) {
            Ok(v) => v,
            Err(e) => {
                let preview: String = body_text.chars().take(200).collect();
                tracing::warn!(error = %e, body = %preview, "openai list_models: JSON parse failed");
                return Vec::new();
            }
        };
        let ids = extract_model_ids(&parsed);
        if ids.is_empty() {
            // No recognizable shape — log a fat preview + the
            // top-level object's keys so we can teach the parser
            // the next variant we encounter without another round
            // of debugging.
            let preview: String = body_text.chars().take(2000).collect();
            let top_keys: Vec<String> = parsed
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            let first_entry_keys: Vec<String> = parsed
                .pointer("/models/0")
                .or_else(|| parsed.pointer("/data/0"))
                .and_then(|v| v.as_object())
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            tracing::warn!(
                top_keys = ?top_keys,
                first_entry_keys = ?first_entry_keys,
                body = %preview,
                "openai list_models: response had no recognizable model list"
            );
        }
        ids.into_iter()
            .map(|id| make_model_info(id, crate::provider_id::ProviderId::OpenaiCodex))
            .collect()
    }

    async fn fetch_models(&mut self) -> Result<Vec<crate::model_pool::ModelInfo>, ProviderError> {
        self.ensure_valid_token().await?;
        let pid = crate::provider_id::ProviderId::OpenaiCodex;
        if self.api_url.contains("/backend-api/codex/responses") {
            let url = codex_models_url(&self.api_url);
            // Codex OAuth and public ChatGPT plan-usage tokens have different
            // scopes. Keep this credential on its selected Codex endpoint;
            // /v1/models requires api.model.read, which this login may lack.
            return models_from_listing(&self.get_models_json(&url).await?, false, pid);
        }
        // API key: Codex metadata is only on the ChatGPT backend. Try it
        // first, then fall back to ids-only `/v1/models`.
        let backend = self.chatgpt_models_url.clone();
        let attempt =
            tokio::time::timeout(self.catalog_attempt_timeout, self.get_models_json(&backend))
                .await
                .unwrap_or_else(|_| {
                    Err(ProviderError::Http(format!(
                        "codex model catalog did not answer within {}s",
                        self.catalog_attempt_timeout.as_secs_f32()
                    )))
                });
        match attempt {
            Ok(v) => match models_from_listing(&v, true, pid) {
                Ok(models) if !models.is_empty() => return Ok(models),
                // A 200 whose every entry is `supported_in_api: false`
                // (or that lists nothing): nothing usable with an API key.
                Ok(_) => tracing::debug!(
                    "codex model catalog has no API-usable models with an API key; \
                     falling back to /v1/models"
                ),
                Err(e) => tracing::debug!(
                    error = %e,
                    "codex model catalog has an unrecognized shape with an API key; \
                     falling back to /v1/models"
                ),
            },
            Err(e) => {
                tracing::debug!(error = %e, "codex model catalog unavailable with an API key; falling back to /v1/models")
            }
        }
        let base = self
            .api_url
            .trim_end_matches("/v1/responses")
            .trim_end_matches('/');
        let v = self.get_models_json(&format!("{base}/v1/models")).await?;
        models_from_listing(&v, false, pid)
    }
}

/// The token state an OpenAI OAuth refresh produced.
struct RefreshedOpenAiToken {
    access_token: String,
    refresh_token: String,
    expires_ms: u64,
    account_id: String,
}

/// The client's token state from a refresher's credential.
fn refreshed_openai_token(
    creds: AuthCredentials,
    account_id: String,
) -> Result<RefreshedOpenAiToken, ProviderError> {
    let AuthCredentials::OAuth {
        access,
        refresh,
        expires,
        extra,
    } = creds
    else {
        return Err(ProviderError::TokenRefreshFailed(
            "the credential store returned an API key for an OAuth refresh".into(),
        ));
    };
    let account_id = account_id_of(&access, &extra).unwrap_or(account_id);
    Ok(RefreshedOpenAiToken {
        access_token: access,
        refresh_token: refresh,
        expires_ms: expires,
        account_id,
    })
}

/// Refresh the OpenAI OAuth token and persist the rotated credentials via the
/// CredentialStore or auth.json. Owns everything it needs so it can run as its
/// own task (see `OpenAiCodexClient::ensure_valid_token`).
async fn refresh_and_persist_openai_token(
    client: ClientWithMiddleware,
    token_url: String,
    refresh_token: String,
    account_id: String,
    credential_store: Option<Arc<dyn crate::credential_source::CredentialSource>>,
    auth_json_path: Option<PathBuf>,
) -> Result<RefreshedOpenAiToken, ProviderError> {
    info!("refreshing OpenAI OAuth token");

    // OpenAI token endpoint accepts JSON, not form-urlencoded
    // (matches the Codex CLI's request_chatgpt_token_refresh implementation)
    let response = client
        .post(&token_url)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "client_id": OPENAI_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": &refresh_token,
        }))
        .send()
        .await
        .map_err(|e| ProviderError::TokenRefreshFailed(e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(ProviderError::TokenRefreshFailed(format!(
            "HTTP {status}: {}",
            truncate_error(&body, 500)
        )));
    }

    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| ProviderError::TokenRefreshFailed(e.to_string()))?;

    let access_token = body["access_token"]
        .as_str()
        .ok_or_else(|| ProviderError::TokenRefreshFailed("missing access_token".into()))?
        .to_string();
    let refresh_token = body["refresh_token"]
        .as_str()
        .map(str::to_string)
        .unwrap_or(refresh_token);
    // The grant rotates the ID token too; persisted like codex-rs does.
    let id_token = body["id_token"].as_str().map(str::to_string);

    let expires_in_secs = body["expires_in"].as_u64().unwrap_or(3600);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let expires_ms = now_ms + (expires_in_secs * 1000);

    // Update account_id from the new tokens
    let account_id = extract_account_id(&access_token)
        .or_else(|| id_token.as_deref().and_then(extract_account_id))
        .unwrap_or(account_id);

    info!("OpenAI token refreshed, expires in {expires_in_secs}s");

    // Persist refreshed credentials via CredentialStore or legacy path
    let mut extra = HashMap::new();
    if !account_id.is_empty() {
        extra.insert(
            "account_id".to_string(),
            serde_json::Value::String(account_id.clone()),
        );
    }
    if let Some(id_token) = id_token {
        extra.insert("id_token".to_string(), serde_json::Value::String(id_token));
    }
    let creds = AuthCredentials::OAuth {
        access: access_token.clone(),
        refresh: refresh_token.clone(),
        expires: expires_ms,
        extra,
    };
    if let Some(ref store) = credential_store {
        if let Err(e) = store.update(crate::provider_id::ProviderId::OpenaiCodex, creds) {
            error!(error = %e, "the refreshed OpenAI token could not be persisted via the credential store; this process keeps using it, the next one will need to log in again");
        }
    } else if let Some(ref path) = auth_json_path {
        if let Err(e) =
            save_provider_auth(path, crate::provider_id::ProviderId::OpenaiCodex, &creds)
        {
            error!(path = %path.display(), error = %e, "the refreshed OpenAI token could not be written; this process keeps using it, the next one will need to log in again");
        }
    }

    Ok(RefreshedOpenAiToken {
        access_token,
        refresh_token,
        expires_ms,
        account_id,
    })
}

/// Lenient model-id extractor for the assorted shapes OpenAI's
/// listing endpoints return. Handles all the variants we've seen:
///
/// - `{ "data":   [{"id":"gpt-5"}, ...] }` — api.openai.com /v1/models.
/// - `{ "models": [{"slug":"gpt-5","display_name":"...", ...}, ...] }`
///   — chatgpt.com `/backend-api/codex/models` (current production
///   shape, observed 2026-05). The objects carry rich metadata
///   per-model (context window, supported reasoning levels, etc.);
///   we only need the model id, which lives in `slug`.
/// - `{ "models": [{"id":"gpt-5"}, ...] }` — chatgpt.com's older
///   shape, kept for forward-compat with rollouts that revert.
/// - `{ "models": ["gpt-5", ...] }` — defensive: array of strings.
/// - `[ "gpt-5", ... ]` / `[{"id":"gpt-5"}, ...]` — defensive:
///   bare top-level array.
///
/// Object entries probe `id` first (legacy / api-key path), then
/// `slug` (current chatgpt.com), then `display_name` as a last
/// resort. Strings are taken as-is.
///
/// Free function so the unit tests below can exercise it directly
/// without spinning up an HTTP mock.
pub(crate) fn extract_model_ids(parsed: &serde_json::Value) -> Vec<String> {
    fn entries_from_array(arr: &[serde_json::Value]) -> Vec<String> {
        arr.iter().filter_map(listing_entry_id).collect()
    }

    if let serde_json::Value::Array(arr) = parsed {
        return entries_from_array(arr);
    }
    if let Some(arr) = parsed.get("data").and_then(|v| v.as_array()) {
        let ids = entries_from_array(arr);
        if !ids.is_empty() {
            return ids;
        }
    }
    if let Some(arr) = parsed.get("models").and_then(|v| v.as_array()) {
        return entries_from_array(arr);
    }
    Vec::new()
}

/// The model id of one listing entry: a non-empty plain string is the id
/// itself; an object probes `id`, `slug`, `display_name`, then `name` (first non-empty).
/// The one order every listing path uses, so `list_models` and
/// `fetch_models` can never name the same model differently.
fn listing_entry_id(v: &serde_json::Value) -> Option<String> {
    // Rich catalogs include hidden/internal entries. Missing visibility is
    // retained for older listings, public API IDs, and custom gateways.
    if v.get("visibility")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|visibility| visibility != "list")
    {
        return None;
    }
    match v {
        // An empty string is no more an id than an empty object field is.
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Object(_) => ["id", "slug", "display_name", "name"]
            .iter()
            .find_map(|k| v.get(*k).and_then(|x| x.as_str()).filter(|s| !s.is_empty()))
            .map(str::to_string),
        _ => None,
    }
}

/// A Codex `/codex/models` entry's usable input limit (spec §3):
/// `context_window × effective_context_window_percent / 100` (percent
/// defaults to 95, as in Codex), falling back to `max_context_window`
/// when `context_window` is absent. 0 means unknown.
pub(crate) fn codex_input_limit(entry: &serde_json::Value) -> u32 {
    let window = entry
        .get("context_window")
        .and_then(|v| v.as_u64())
        .or_else(|| entry.get("max_context_window").and_then(|v| v.as_u64()));
    let Some(window) = window else { return 0 };
    let pct = entry
        .get("effective_context_window_percent")
        .and_then(|v| v.as_u64())
        .unwrap_or(95)
        .clamp(1, 100);
    u32::try_from(window.saturating_mul(pct) / 100).unwrap_or(u32::MAX)
}

/// Model listing → `ModelInfo`s. The Codex `models` array carries limits
/// (`codex_input_limit`); the public `/v1/models` `data` array, a bare
/// top-level array, and plain string entries carry ids only (limits 0). In
/// API-key mode, entries with `supported_in_api: false` are dropped.
///
/// A body with none of those arrays is an `Err` — never an empty catalog:
/// "the server listed no models" (`{"models": []}`) and "the server sent
/// something this parser does not understand" must not look alike. Of the
/// recognized arrays the first non-empty one wins (top-level, `models`,
/// `data`); if all are empty the catalog is genuinely empty.
pub(crate) fn models_from_listing(
    parsed: &serde_json::Value,
    api_key_mode: bool,
    provider: crate::provider_id::ProviderId,
) -> Result<Vec<crate::model_pool::ModelInfo>, ProviderError> {
    let candidates = [
        parsed.as_array(),
        parsed.get("models").and_then(|v| v.as_array()),
        parsed.get("data").and_then(|v| v.as_array()),
    ];
    let Some(arr) = candidates
        .iter()
        .flatten()
        .find(|a| !a.is_empty())
        .or_else(|| candidates.iter().flatten().next())
    else {
        return Err(crate::error::listing_shape_error(
            "openai_codex",
            "a `models` array, a `data` array, or a top-level array",
            parsed,
        ));
    };
    Ok(arr
        .iter()
        .filter(|e| {
            !(api_key_mode && e.get("supported_in_api").and_then(|v| v.as_bool()) == Some(false))
        })
        .filter_map(|e| {
            let mut mi = make_model_info(listing_entry_id(e)?, provider);
            mi.context_window = codex_input_limit(e);
            Some(mi)
        })
        .collect())
}

// ── model_pool helper ────────────────────────────────────────────────

fn make_model_info(
    id: String,
    provider: crate::provider_id::ProviderId,
) -> crate::model_pool::ModelInfo {
    crate::model_pool::ModelInfo {
        id,
        provider,
        context_window: 0,
        max_output_tokens: 0,
        capabilities: Vec::new(),
        cost: crate::model_pool::ModelCost::default(),
        status: crate::model_pool::ModelStatus::default(),
    }
}

// ── Helpers ──────────────────────────────────────────────────────────

/// The ChatGPT account id a stored credential identifies: the access
/// token's claim, else the stored ID token's (`extra.id_token`, the token
/// codex-rs reads it from — persisted by the login and every refresh), else
/// an `account_id` / `accountId` recorded in `extra`.
fn account_id_of(access: &str, extra: &HashMap<String, serde_json::Value>) -> Option<String> {
    let from_extra = |key: &str| extra.get(key).and_then(|v| v.as_str()).map(String::from);
    extract_account_id(access)
        .or_else(|| from_extra("id_token").and_then(|t| extract_account_id(&t)))
        .or_else(|| from_extra("account_id"))
        .or_else(|| from_extra("accountId"))
}

/// Extract chatgpt_account_id from an OpenAI JWT (an access token or an ID
/// token: both carry the claim under `https://api.openai.com/auth`).
fn extract_account_id(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    // JWT payload is base64url-encoded
    let payload = base64_decode_jwt(parts[1])?;
    let json: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    json.get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(|id| id.as_str())
        .map(String::from)
}

/// Base64url decode (JWT uses URL-safe base64 without padding).
fn base64_decode_jwt(input: &str) -> Option<Vec<u8>> {
    // Add padding if needed
    let padded = match input.len() % 4 {
        2 => format!("{input}=="),
        3 => format!("{input}="),
        _ => input.to_string(),
    };
    // URL-safe → standard base64
    let standard = padded.replace('-', "+").replace('_', "/");
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &standard).ok()
}

/// Normalize a tool call ID to fit within 64 characters.
/// OpenAI uses long composite IDs like "call_xxx|fc_xxx".
/// Uses a stable hex encoding (no non-deterministic hashing).
fn normalize_tool_call_id(id: &str) -> String {
    if id.len() <= 64 {
        return id.to_string();
    }
    // Stable hash: take first 20 chars + hex-encode last 16 bytes for uniqueness
    let prefix = &id[..20.min(id.len())];
    let suffix_bytes = id.as_bytes();
    // Simple stable hash: sum pairs of bytes into hex
    let mut hash: u64 = 0;
    for (i, &b) in suffix_bytes.iter().enumerate() {
        hash = hash
            .wrapping_mul(31)
            .wrapping_add(b as u64)
            .wrapping_add(i as u64);
    }
    let sanitized_prefix: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    format!("fc_{sanitized_prefix}_{hash:016x}")
}

/// The text of the first `refusal` part in a message item's `content`.
fn refusal_in_parts(parts: &[serde_json::Value]) -> Option<String> {
    parts
        .iter()
        .find(|p| p["type"].as_str() == Some("refusal"))
        .and_then(|p| p["refusal"].as_str())
        .map(str::to_string)
}

/// Whether a terminal response called a function: a `function_call` item in
/// its `output`, or a `ToolUse` block already streamed into `content` (some
/// backends send `output: []` on the terminal event).
fn has_function_call(resp: &serde_json::Value, content: &[ContentBlock]) -> bool {
    content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
        || resp
            .get("output")
            .and_then(|o| o.as_array())
            .is_some_and(|items| {
                items
                    .iter()
                    .any(|i| i["type"].as_str() == Some("function_call"))
            })
}

/// Token usage off a Responses `usage` object.
///
/// `output_tokens` already includes reasoning tokens on the Codex wire, so
/// `reasoning_tokens` stays at 0 (see the contrast note on
/// `Usage::reasoning_tokens`). Prompt-cache hits live under
/// `input_tokens_details.cached_tokens` and cache writes under
/// `input_tokens_details.cache_write_tokens` (split by lifetime in
/// `cache_write_tokens_details.{ttl_30m_tokens, ttl_12h_tokens}`); both are
/// subsets of `input_tokens`, the convention the cost calculator assumes.
/// OpenAI reports writes only "when available": a missing count is kept
/// apart from a reported zero (`cache_write_unreported`), since those writes
/// are then priced as plain input.
fn usage_from_value(usage: &serde_json::Value) -> Usage {
    let details = &usage["input_tokens_details"];
    let cache_write = details["cache_write_tokens"].as_u64();
    Usage {
        input_tokens: usage["input_tokens"].as_u64().unwrap_or(0) as u32,
        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0) as u32,
        cached_tokens: details["cached_tokens"].as_u64().unwrap_or(0) as u32,
        cache_write_tokens: cache_write.unwrap_or(0) as u32,
        cache_write_long_tokens: details["cache_write_tokens_details"]["ttl_12h_tokens"]
            .as_u64()
            .unwrap_or(0)
            .min(cache_write.unwrap_or(0)) as u32,
        cache_write_unreported: cache_write.is_none(),
        ..Default::default()
    }
}

/// Read usage off a terminal `response` object (`completed` and `incomplete`
/// share it) into the accumulator and report it to the caller.
fn absorb_terminal_response(
    acc: &mut ResponseAccumulator,
    resp: &serde_json::Value,
    on_event: &mut (impl FnMut(StreamEvent) + ?Sized),
) {
    if let Some(usage) = resp.get("usage").filter(|u| !u.is_null()) {
        let usage = usage_from_value(usage);
        acc.usage = usage.clone();
        on_event(StreamEvent::UsageSnapshot(usage));
    }
}

/// How a terminal Responses `response` object ended, from its `status` and
/// `incomplete_details`. `incomplete_event` is true for a
/// `response.incomplete` event, whose status is incomplete whatever the
/// object says. A `function_call` item makes a completed response
/// `ToolUse` but never overrides an incomplete or cancelled one.
fn responses_stop(
    resp: &serde_json::Value,
    incomplete_event: bool,
    has_function_call: bool,
) -> Stop {
    let status = resp["status"].as_str();
    if incomplete_event || status == Some("incomplete") {
        let details = resp.get("incomplete_details").filter(|d| !d.is_null());
        let wire = details.and_then(|d| d["reason"].as_str());
        let mut stop = Stop::from_wire(
            crate::stop::map::responses_incomplete(wire),
            "openai-codex",
            Some(wire.unwrap_or("incomplete")),
        );
        if let Some(d) = details {
            stop.set_detail("incomplete_details", d.clone());
        }
        return stop;
    }
    if status == Some("cancelled") {
        return Stop::from_wire(StopReason::Incomplete, "openai-codex", Some("cancelled"));
    }
    // `failed`, `queued` and `in_progress` are not a finished answer.
    if let Some(other) = status.filter(|s| *s != "completed") {
        return Stop::from_wire(StopReason::Incomplete, "openai-codex", Some(other));
    }
    let reason = if has_function_call {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };
    Stop::from_wire(reason, "openai-codex", Some("completed"))
}

/// One function call's block. Empty or whitespace-only arguments are a
/// zero-parameter call (`{}`); anything else must parse, and a call needs a
/// name. On failure the record the stop's `bad_tool` detail carries is
/// returned. Shared by the streaming and non-streaming paths.
fn tool_call_block(
    id: String,
    name: String,
    arguments: &str,
) -> Result<ContentBlock, serde_json::Value> {
    if name.is_empty() {
        warn!(id = %id, "dropping tool call with no function name");
        return Err(serde_json::json!({
            "name": "",
            "id": id,
            "error": "tool call has no function name",
        }));
    }
    let arguments = if arguments.trim().is_empty() {
        "{}"
    } else {
        arguments
    };
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(input) => Ok(ContentBlock::ToolUse { id, name, input }),
        Err(e) => {
            warn!(tool = %name, error = %e, "dropping tool call with unparseable arguments");
            Err(serde_json::json!({
                "name": name,
                "id": id,
                "error": e.to_string(),
            }))
        }
    }
}

/// Apply the tool-use promotion, the refusal override, then the bad-tool
/// rule to a reply's stop. Shared by the streaming and non-streaming paths
/// so they cannot drift. Only `EndTurn` and `Unreported` become `ToolUse`
/// when the reply carries tool calls (the rule every provider shares). A
/// refusal keeps the provider's own wire value.
fn finalize_stop(
    stop: Option<Stop>,
    has_tool_use: bool,
    refusal: &str,
    bad_tool: Option<serde_json::Value>,
) -> Stop {
    let mut stop =
        stop.unwrap_or_else(|| Stop::from_wire(StopReason::Unreported, "openai-codex", None));
    if has_tool_use && matches!(stop.reason, StopReason::EndTurn | StopReason::Unreported) {
        stop.reason = StopReason::ToolUse;
    }
    if !refusal.is_empty() {
        stop.reason = StopReason::Refusal;
        stop.refusal = Some(RefusalDetail {
            category: None,
            explanation: Some(refusal.to_string()),
            recommended_model: None,
            source: RefusalSource::Model,
        });
    }
    stop.apply_bad_tool(bad_tool);
    stop
}

/// Parse a complete (non-streaming) Responses API response into LlmResponse.
#[allow(dead_code)]
fn parse_response(json: &serde_json::Value) -> Result<LlmResponse, ProviderError> {
    if json["status"].as_str() == Some("failed") {
        let error = json
            .get("error")
            .filter(|e| !e.is_null())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"message": "response failed (no details)"}));
        return Err(ProviderError::Reply(Box::new(
            crate::reply_error::parse_error_value(
                "openai-codex",
                crate::reply_error::ErrorOrigin::Stream,
                &error,
            ),
        )));
    }

    let id = json["id"].as_str().unwrap_or("").to_string();
    let model = json["model"].as_str().unwrap_or("").to_string();

    let mut content = Vec::new();
    let mut raw_output: Vec<serde_json::Value> = Vec::new();
    let mut refusal = String::new();
    let mut bad_tool: Option<serde_json::Value> = None;

    if let Some(output) = json.get("output").and_then(|o| o.as_array()) {
        for item in output {
            // Capture every item verbatim, whatever its type — the replay has
            // to reproduce the server's own array exactly (see
            // `reasoning_block_from_output`).
            raw_output.push(item.clone());

            match item["type"].as_str() {
                Some("message") => {
                    if let Some(blocks) = item.get("content").and_then(|c| c.as_array()) {
                        if let Some(text) = refusal_in_parts(blocks) {
                            refusal = text;
                        }
                        for block in blocks {
                            if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                                content.push(ContentBlock::Text {
                                    text: text.to_string(),
                                });
                            }
                        }
                    }
                }
                Some("function_call") => {
                    let call_id = item["call_id"].as_str().unwrap_or("").to_string();
                    let name = desanitize_openai_tool_name(item["name"].as_str().unwrap_or(""));
                    let arguments = item["arguments"].as_str().unwrap_or("");
                    match tool_call_block(call_id, name, arguments) {
                        Ok(block) => content.push(block),
                        Err(bad) => bad_tool = Some(bad),
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(block) = reasoning_block_from_output(raw_output, &model, "") {
        content.insert(0, block);
    }

    let has_tool_use = content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
    let stop = finalize_stop(
        Some(responses_stop(
            json,
            false,
            has_function_call(json, &content),
        )),
        has_tool_use,
        &refusal,
        bad_tool,
    );

    let usage = json
        .get("usage")
        .filter(|u| !u.is_null())
        .map(usage_from_value)
        .unwrap_or_default();

    Ok(LlmResponse {
        id,
        model,
        content,
        stop,
        usage,
    })
}

/// Truncate an error message to a maximum length (UTF-8 safe).
fn truncate_error(text: &str, max_len: usize) -> String {
    if text.len() <= max_len {
        text.to_string()
    } else {
        // Find last valid char boundary at or before max_len
        let end = (0..=max_len)
            .rev()
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(0);
        format!("{}...", &text[..end])
    }
}

/// Stream accumulator for building LlmResponse from SSE events.
struct ResponseAccumulator {
    id: String,
    model: String,
    text: String,
    content_blocks: Vec<ContentBlock>,
    /// Set by the terminal event; `None` until one arrives.
    stop: Option<Stop>,
    /// True once `response.completed` or `response.incomplete` arrived.
    terminal_seen: bool,
    /// Streamed refusal text (`response.refusal.*` or a refusal content part).
    refusal: String,
    /// The last function call whose arguments did not parse. Only the last
    /// is kept, as in the Anthropic accumulator.
    bad_tool: Option<serde_json::Value>,
    /// The terminal event's usage; `None` counts until one arrives.
    usage: Usage,
    current_tool_id: Option<String>,
    current_tool_name: Option<String>,
    current_tool_input: String,
    /// Every `response.output_item.done` item, verbatim and in arrival order.
    raw_output: Vec<serde_json::Value>,
    /// Streamed `reasoning_summary_text` deltas — display fallback only.
    reasoning_summary: String,
}

impl ResponseAccumulator {
    fn new() -> Self {
        Self {
            id: String::new(),
            model: String::new(),
            text: String::new(),
            content_blocks: Vec::new(),
            stop: None,
            terminal_seen: false,
            refusal: String::new(),
            bad_tool: None,
            usage: Usage::default(),
            current_tool_id: None,
            current_tool_name: None,
            current_tool_input: String::new(),
            raw_output: Vec::new(),
            reasoning_summary: String::new(),
        }
    }

    fn into_response(self) -> Result<LlmResponse, ProviderError> {
        if self.id.is_empty() && self.text.is_empty() && self.content_blocks.is_empty() {
            return Err(ProviderError::UnexpectedEndOfStream);
        }
        if !self.terminal_seen {
            return Err(ProviderError::IncompleteStream(
                "openai-codex: no terminal response event".into(),
            ));
        }
        let mut content = Vec::new();
        if !self.text.is_empty() {
            content.push(ContentBlock::Text { text: self.text });
        }
        content.extend(self.content_blocks);

        if let Some(block) =
            reasoning_block_from_output(self.raw_output, &self.model, &self.reasoning_summary)
        {
            content.insert(0, block);
        }

        let has_tool_use = content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
        Ok(LlmResponse {
            id: self.id,
            model: self.model,
            content,
            stop: finalize_stop(self.stop, has_tool_use, &self.refusal, self.bad_tool),
            usage: self.usage,
        })
    }
}

#[cfg(test)]
mod llm_provider_impl_tests {
    use super::*;
    use crate::auth::AuthCredentials;
    use crate::provider::LlmProvider;
    use crate::provider_id::ProviderId;

    #[test]
    fn implements_llm_provider_trait() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).expect("new");
        // The trait object cast must succeed. If `OpenAiCodexClient`
        // does not impl `LlmProvider`, this fails to compile.
        let boxed: Box<dyn LlmProvider> = Box::new(client);
        assert_eq!(boxed.provider_id(), ProviderId::OpenaiCodex);
        assert!(!boxed.default_model().is_empty());
    }
}

#[cfg(test)]
mod tool_name_sanitize_tests {
    use super::*;

    #[test]
    fn sanitize_replaces_dots_with_escape() {
        assert_eq!(
            sanitize_openai_tool_name("scm.repos.list_owned"),
            "scm__dot__repos__dot__list_owned",
        );
    }

    #[test]
    fn sanitize_is_a_noop_for_clean_names() {
        assert_eq!(sanitize_openai_tool_name("read_file"), "read_file");
        assert_eq!(sanitize_openai_tool_name("write-file"), "write-file");
    }

    #[test]
    fn round_trip_is_identity() {
        for name in [
            "read_file",
            "scm.repos.list_owned",
            "issues.update",
            "github.workflows_dispatch",
            "weird-but-valid-name",
        ] {
            let escaped = sanitize_openai_tool_name(name);
            assert_eq!(desanitize_openai_tool_name(&escaped), name, "round-trip");
        }
    }

    #[test]
    fn sanitized_names_pass_openai_regex() {
        // OpenAI rejects tool names not matching ^[a-zA-Z0-9_-]+$.
        // Confirm the escape produces compliant strings for every
        // dotted name in the live MCP catalog shape.
        let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        for input in [
            "scm.repos.list_owned",
            "scm.branches.list",
            "scm.files.read",
            "scm.prs.create",
            "issues.list_open",
            "github.workflows_dispatch",
            "gitlab.pipeline_trigger",
        ] {
            let out = sanitize_openai_tool_name(input);
            assert!(out.chars().all(allowed), "non-compliant char in {out}");
        }
    }

    #[test]
    fn build_request_body_emits_sanitized_tool_name() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).expect("new");
        let req = LlmRequest {
            model: "gpt-5".into(),
            system: None,
            messages: vec![Message::user("hi")],
            max_tokens: Some(10),
            tools: vec![ToolDefinition {
                name: "scm.repos.list_owned".into(),
                description: "list owned repos".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            cell_id: None,
            trace_id: None,
            thinking: None,
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };
        let body = client.build_request_body(&req, false);
        let tools = body["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "scm__dot__repos__dot__list_owned");
    }

    /// A request like the compaction summariser's: `disable_prompt_cache`
    /// set, no tools.
    fn summary_like_request(model: &str, disable_prompt_cache: bool) -> LlmRequest {
        LlmRequest {
            model: model.into(),
            system: Some("summarise".into()),
            messages: vec![Message::user("the history")],
            max_tokens: Some(10),
            disable_prompt_cache,
            ..Default::default()
        }
    }

    fn api_key_client() -> OpenAiCodexClient {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).expect("new")
    }

    #[test]
    fn model_supports_prompt_cache_options_is_gpt_5_6_and_later_only() {
        for yes in [
            "gpt-5.6-sol",
            "gpt-5.6-cyber",
            "gpt-5.10",
            "gpt-6",
            "gpt-6-luna",
            "gpt-6.1-sol",
            "gpt-6.3-astra",
            "gpt-7",
        ] {
            assert!(model_supports_prompt_cache_options(yes), "{yes}");
        }
        for no in [
            "gpt-5.5",
            "gpt-5.5-pro",
            "gpt-5.4-mini",
            "gpt-5",
            "gpt-5-mini",
            "gpt-4.1",
            "gpt-daybreak-blue-latest",
            "o3",
            "gpt-",
            "gpt-6.x",
            "",
        ] {
            assert!(!model_supports_prompt_cache_options(no), "{no}");
        }
    }

    /// A summary call (`disable_prompt_cache`) on the platform route with a
    /// gpt-5.6+ model asks for explicit-mode caching with no breakpoint, the
    /// documented way to write no prompt cache.
    #[test]
    fn summary_call_sends_explicit_cache_mode_on_the_platform_route() {
        let client = api_key_client();
        assert_eq!(client.api_url, DEFAULT_API_URL);
        let body = client.build_request_body(&summary_like_request("gpt-5.6-sol", true), true);
        assert_eq!(
            body["prompt_cache_options"],
            serde_json::json!({ "mode": "explicit" })
        );
        // No breakpoint anywhere in the body.
        assert!(!body.to_string().contains("prompt_cache_breakpoint"));
    }

    /// Normal turns, older models and the ChatGPT-OAuth Codex backend never
    /// carry it.
    #[test]
    fn explicit_cache_mode_is_sent_only_on_summary_calls_where_documented() {
        let client = api_key_client();
        let turn = client.build_request_body(&summary_like_request("gpt-5.6-sol", false), true);
        assert!(turn.get("prompt_cache_options").is_none(), "{turn}");
        let older = client.build_request_body(&summary_like_request("gpt-5.5", true), true);
        assert!(older.get("prompt_cache_options").is_none(), "{older}");

        let mut codex = api_key_client();
        codex.api_url = CODEX_BACKEND_URL.into();
        let backend = codex.build_request_body(&summary_like_request("gpt-5.6-sol", true), true);
        assert!(backend.get("prompt_cache_options").is_none(), "{backend}");
    }

    fn body_lacks_cache_options(req: &httpmock::prelude::HttpMockRequest) -> bool {
        !req.body
            .as_deref()
            .is_some_and(|b| String::from_utf8_lossy(b).contains("prompt_cache_options"))
    }

    /// A 400 naming `prompt_cache_options` turns it off for the client's life
    /// and comes back as `CacheOptionsUnavailable`; the retry goes out without
    /// it and succeeds.
    #[tokio::test]
    async fn a_400_naming_prompt_cache_options_disables_it_for_the_client() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let refused = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/responses")
                .body_contains("prompt_cache_options");
            then.status(400).body(
                r#"{"error":{"message":"Unknown parameter: 'prompt_cache_options'.","type":"invalid_request_error","param":"prompt_cache_options","code":"unknown_parameter"}}"#,
            );
        });
        let without = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/responses")
                .matches(body_lacks_cache_options);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_s\",",
                    "\"model\":\"gpt-5.6-sol\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_s\",",
                    "\"model\":\"gpt-5.6-sol\",\"status\":\"completed\",\"output\":[{\"type\":",
                    "\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",",
                    "\"text\":\"summary\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":1,",
                    "\"input_tokens_details\":{\"cached_tokens\":0,\"cache_write_tokens\":0}}}}\n\n",
                ));
        });
        let mut client = api_key_client();
        client.api_url = format!("{}/v1/responses", server.url(""));
        let request = summary_like_request("gpt-5.6-sol", true);

        let first = client.send(&request).await.unwrap_err();
        assert!(
            matches!(&first, ProviderError::CacheOptionsUnavailable { message } if message.contains("prompt_cache_options")),
            "{first:?}"
        );
        let second = client.send(&request).await.expect("the retry succeeds");
        assert_eq!(second.usage.cache_write_tokens, 0);
        refused.assert_hits(1);
        without.assert_hits(1);
    }

    /// A 400 that doesn't name the option is the plain API error, and the
    /// option keeps being sent.
    #[tokio::test]
    async fn an_unrelated_400_keeps_explicit_cache_mode() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let refused = server.mock(|when, then| {
            when.method(POST).path("/v1/responses");
            then.status(400).body(
                r#"{"error":{"message":"Invalid 'input': too long.","type":"invalid_request_error"}}"#,
            );
        });
        let mut client = api_key_client();
        client.api_url = format!("{}/v1/responses", server.url(""));
        let request = summary_like_request("gpt-5.6-sol", true);
        let err = client.send(&request).await.unwrap_err();
        assert!(
            !matches!(err, ProviderError::CacheOptionsUnavailable { .. }),
            "{err:?}"
        );
        assert!(client
            .build_request_body(&request, true)
            .get("prompt_cache_options")
            .is_some());
        refused.assert_hits(1);
    }

    #[test]
    fn build_request_body_emits_cyber_access_program() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).expect("new");

        // Unset → no access_programs object at all.
        let plain = LlmRequest {
            model: "gpt-5.6-cyber".into(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        };
        let body = client.build_request_body(&plain, false);
        assert!(
            body.get("access_programs").is_none(),
            "no access_programs when cyber is unset"
        );

        // Set → access_programs.cyber carries the wire token.
        let red = LlmRequest {
            model: "gpt-5.6-cyber".into(),
            messages: vec![Message::user("hi")],
            openai_cyber_access: Some(CyberAccessProgram::DaybreakRed),
            ..Default::default()
        };
        let body = client.build_request_body(&red, false);
        assert_eq!(body["access_programs"]["cyber"], "daybreak_red");

        let blue = LlmRequest {
            model: "gpt-6-sol".into(),
            messages: vec![Message::user("hi")],
            openai_cyber_access: Some(CyberAccessProgram::DaybreakBlue),
            ..Default::default()
        };
        let body = client.build_request_body(&blue, false);
        assert_eq!(body["access_programs"]["cyber"], "daybreak_blue");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_request_body_basic() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        let request = LlmRequest {
            model: "gpt-4.1".into(),
            system: Some("Be helpful.".into()),
            messages: vec![Message::user("Hello")],
            max_tokens: Some(1024),
            tools: vec![],
            cell_id: None,
            trace_id: None,
            thinking: None,
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, true);
        assert_eq!(body["model"], "gpt-4.1");
        assert_eq!(body["instructions"], "Be helpful.");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert!(body["input"].as_array().unwrap().len() == 1);
    }

    #[test]
    fn test_build_request_body_with_tools() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        let request = LlmRequest {
            model: "gpt-4.1".into(),
            system: None,
            messages: vec![Message::user("read file")],
            max_tokens: Some(1024),
            tools: vec![ToolDefinition {
                name: "read_file".into(),
                description: "Read a file".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            cell_id: None,
            trace_id: None,
            thinking: None,
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, false);
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "read_file");
        assert_eq!(tools[0]["type"], "function");
    }

    #[test]
    fn test_build_request_body_with_reasoning() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        let mut request = LlmRequest {
            model: "o3".into(),
            system: None,
            messages: vec![Message::user("think")],
            max_tokens: Some(8000),
            tools: vec![],
            cell_id: None,
            trace_id: None,
            thinking: Some(crate::model_tier::ThinkingLevel::High),
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, false);
        assert_eq!(body["reasoning"]["effort"], "high");
        request.model = "gpt-6.1-sol".into();
        assert_eq!(
            client.build_request_body(&request, false)["reasoning"]["effort"],
            "high"
        );
    }

    #[test]
    fn test_build_request_body_reasoning_max() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        let request = LlmRequest {
            model: "gpt-5.2".into(),
            system: None,
            messages: vec![Message::user("deep")],
            max_tokens: Some(32000),
            tools: vec![],
            cell_id: None,
            trace_id: None,
            thinking: Some(crate::model_tier::ThinkingLevel::Max),
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, false);
        assert_eq!(body["reasoning"]["effort"], "xhigh");
    }

    #[test]
    fn test_parse_response_text() {
        let json = serde_json::json!({
            "id": "resp_123",
            "model": "gpt-4.1",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Hello!"}]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
        });

        let response = parse_response(&json).unwrap();
        assert_eq!(response.id, "resp_123");
        assert_eq!(response.model, "gpt-4.1");
        assert_eq!(response.text(), Some("Hello!"));
        assert_eq!(response.stop.reason, StopReason::EndTurn);
        assert_eq!(response.usage.input_tokens, 10);
        assert_eq!(response.usage.output_tokens, 5);
    }

    #[test]
    fn test_parse_response_tool_call() {
        let json = serde_json::json!({
            "id": "resp_456",
            "model": "gpt-4.1",
            "status": "completed",
            "output": [{
                "type": "function_call",
                "call_id": "call_abc",
                "name": "read_file",
                "arguments": "{\"path\":\"/tmp/test.txt\"}"
            }],
            "usage": {"input_tokens": 20, "output_tokens": 10}
        });

        let response = parse_response(&json).unwrap();
        assert_eq!(response.stop.reason, StopReason::ToolUse);
        let tools = response.tool_calls();
        assert_eq!(tools.len(), 1);
        match &tools[0] {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "call_abc");
                assert_eq!(name, "read_file");
                assert_eq!(input["path"], "/tmp/test.txt");
            }
            _ => panic!("expected ToolUse"),
        }
    }

    #[test]
    fn test_parse_response_incomplete() {
        let json = serde_json::json!({
            "id": "resp_789",
            "model": "gpt-4.1",
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "partial"}]}],
            "usage": {"input_tokens": 5, "output_tokens": 100}
        });

        let response = parse_response(&json).unwrap();
        assert_eq!(response.stop.reason, StopReason::MaxTokens);
        assert_eq!(
            response.stop.wire.value.as_deref(),
            Some("max_output_tokens")
        );

        // No reason given: the stop is `Incomplete`, not a guessed `MaxTokens`.
        let json = serde_json::json!({"id": "r", "model": "m", "status": "incomplete"});
        let response = parse_response(&json).unwrap();
        assert_eq!(response.stop.reason, StopReason::Incomplete);
    }

    #[test]
    fn test_normalize_tool_call_id_short() {
        let id = "call_abc123";
        assert_eq!(normalize_tool_call_id(id), "call_abc123");
    }

    #[test]
    fn test_normalize_tool_call_id_long() {
        let id = "a".repeat(100);
        let normalized = normalize_tool_call_id(&id);
        assert!(normalized.len() <= 64);
        assert!(normalized.starts_with("fc_"));
    }

    #[test]
    fn test_normalize_tool_call_id_deterministic() {
        let id = "a".repeat(100);
        assert_eq!(normalize_tool_call_id(&id), normalize_tool_call_id(&id));
    }

    #[test]
    fn test_extract_account_id_valid_jwt() {
        // Build a valid JWT with the account ID claim
        let header = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            r#"{"alg":"HS256","typ":"JWT"}"#,
        );
        let payload = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acc_test123"}}"#,
        );
        let token = format!("{header}.{payload}.signature");
        assert_eq!(extract_account_id(&token), Some("acc_test123".to_string()));
    }

    /// A JWT whose `https://api.openai.com/auth` claim names `account`.
    fn jwt_for_account(account: &str) -> String {
        let header = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            r#"{"alg":"HS256","typ":"JWT"}"#,
        );
        let payload = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            format!(r#"{{"https://api.openai.com/auth":{{"chatgpt_account_id":"{account}"}}}}"#),
        );
        format!("{header}.{payload}.signature")
    }

    /// The account id comes from the access token's claim, else from the
    /// stored ID token's (what a refresh through the store persists, as
    /// codex-rs does), else from `extra.account_id` — so it survives a
    /// refresh whose access token carries no claim.
    #[test]
    fn the_account_id_falls_back_to_the_stored_id_token() {
        let mut extra = HashMap::new();
        extra.insert(
            "id_token".to_string(),
            serde_json::Value::String(jwt_for_account("acc_from_id")),
        );
        extra.insert(
            "account_id".to_string(),
            serde_json::Value::String("acc_from_extra".into()),
        );
        assert_eq!(
            account_id_of(&jwt_for_account("acc_from_access"), &extra).as_deref(),
            Some("acc_from_access"),
            "the access token's claim wins"
        );
        assert_eq!(
            account_id_of("opaque-access-token", &extra).as_deref(),
            Some("acc_from_id"),
            "then the ID token's"
        );
        extra.remove("id_token");
        assert_eq!(
            account_id_of("opaque-access-token", &extra).as_deref(),
            Some("acc_from_extra"),
            "then the recorded one"
        );

        // The client built from such a credential sends that id.
        let mut extra = HashMap::new();
        extra.insert(
            "id_token".to_string(),
            serde_json::Value::String(jwt_for_account("acc_client")),
        );
        let client = OpenAiCodexClient::new(
            AuthCredentials::OAuth {
                access: "opaque-access-token".into(),
                refresh: "refresh-1".into(),
                expires: 0,
                extra: extra.clone(),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        assert_eq!(client.account_id, "acc_client");
        assert_eq!(client.api_url, CODEX_BACKEND_URL, "a ChatGPT account");

        // And a refresher's credential is read the same way.
        let refreshed = refreshed_openai_token(
            AuthCredentials::OAuth {
                access: "opaque-access-token-2".into(),
                refresh: "refresh-2".into(),
                expires: 0,
                extra,
            },
            "acc_before".into(),
        )
        .unwrap();
        assert_eq!(refreshed.account_id, "acc_client");
    }

    /// The client's own refresh persists the rotated ID token next to the
    /// access and refresh tokens (codex-rs's `persist_tokens`), and takes
    /// the account id from it when the new access token has no claim.
    #[tokio::test]
    async fn a_refresh_persists_the_id_token_and_keeps_the_account_id() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let id_token = jwt_for_account("acc_after");
        let token = server.mock(|when, then| {
            when.method(POST).path("/oauth/token");
            then.status(200).json_body(serde_json::json!({
                "access_token": "opaque-access-2",
                "refresh_token": "refresh-2",
                "id_token": id_token,
                "expires_in": 3600
            }));
        });
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::OAuth {
                access: "opaque-access-1".into(),
                refresh: "refresh-1".into(),
                expires: 1,
                extra: HashMap::new(),
            },
            Some(path.clone()),
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.token_url = server.url("/oauth/token");
        client.ensure_valid_token().await.unwrap();
        token.assert_hits(1);
        assert_eq!(client.account_id, "acc_after");
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &saved[crate::provider_id::ProviderId::OpenaiCodex.auth_key()];
        assert_eq!(entry["refresh"], "refresh-2");
        assert_eq!(entry["id_token"], jwt_for_account("acc_after"));
        assert_eq!(entry["account_id"], "acc_after");
    }

    #[test]
    fn test_extract_account_id_invalid_token() {
        assert_eq!(extract_account_id("not-a-jwt"), None);
        assert_eq!(extract_account_id(""), None);
    }

    #[test]
    fn test_sse_text_streaming() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client = OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        let mut acc = ResponseAccumulator::new();
        let mut events = Vec::new();

        // Simulate SSE events
        let created = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.created","response":{"id":"resp_1","model":"gpt-4.1","status":"in_progress"}}"#.into(),
        };
        client
            .process_sse_event(&created, &mut acc, &mut |e| events.push(format!("{e:?}")))
            .unwrap();

        let delta1 = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.output_text.delta","delta":"Hello "}"#.into(),
        };
        client
            .process_sse_event(&delta1, &mut acc, &mut |e| events.push(format!("{e:?}")))
            .unwrap();

        let delta2 = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.output_text.delta","delta":"world!"}"#.into(),
        };
        client
            .process_sse_event(&delta2, &mut acc, &mut |e| events.push(format!("{e:?}")))
            .unwrap();

        let completed = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.completed","response":{"id":"resp_1","model":"gpt-4.1","status":"completed","output":[],"usage":{"input_tokens":10,"output_tokens":5}}}"#.into(),
        };
        client
            .process_sse_event(&completed, &mut acc, &mut |e| events.push(format!("{e:?}")))
            .unwrap();

        let response = acc.into_response().unwrap();
        assert_eq!(response.id, "resp_1");
        assert_eq!(response.text(), Some("Hello world!"));
        assert_eq!(response.usage.input_tokens, 10);
        assert_eq!(events.len(), 3);
        assert!(events.iter().any(
            |event| event.contains("UsageSnapshot(Usage { input_tokens: 10, output_tokens: 5")
        ));
    }

    #[test]
    fn response_completed_records_cached_input_tokens() {
        // The Responses API reports cache hits under
        // `usage.input_tokens_details.cached_tokens`, a subset of
        // `input_tokens`.
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client = OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        let mut acc = ResponseAccumulator::new();
        let mut usages: Vec<Usage> = Vec::new();
        let delta = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.output_text.delta","delta":"ok"}"#.into(),
        };
        client
            .process_sse_event(&delta, &mut acc, &mut |_e| {})
            .unwrap();
        let completed = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.completed","response":{"id":"resp_c","model":"gpt-5.6-cyber","status":"completed","output":[],"usage":{"input_tokens":2000,"output_tokens":9,"input_tokens_details":{"cached_tokens":1536}}}}"#.into(),
        };
        client
            .process_sse_event(&completed, &mut acc, &mut |e| {
                if let StreamEvent::UsageSnapshot(u) = e {
                    usages.push(u);
                }
            })
            .unwrap();
        assert_eq!(usages.len(), 1);
        assert_eq!(usages[0].input_tokens, 2000);
        assert_eq!(usages[0].cached_tokens, 1536);
        let response = acc.into_response().unwrap();
        assert_eq!(response.usage.cached_tokens, 1536);
    }

    #[test]
    fn test_sse_tool_call_streaming() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client = OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        let mut acc = ResponseAccumulator::new();
        let mut events = Vec::new();

        let created = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.created","response":{"id":"resp_2","model":"gpt-4.1","status":"in_progress"}}"#.into(),
        };
        client
            .process_sse_event(&created, &mut acc, &mut |_| {})
            .unwrap();

        let item_added = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"call_1","name":"read_file"}}"#.into(),
        };
        client
            .process_sse_event(&item_added, &mut acc, &mut |e| {
                events.push(format!("{e:?}"))
            })
            .unwrap();

        let args_delta = crate::sse::SseEvent {
            event_type: "message".into(),
            data:
                r#"{"type":"response.function_call_arguments.delta","delta":"{\"path\":\"/tmp\"}"}"#
                    .into(),
        };
        client
            .process_sse_event(&args_delta, &mut acc, &mut |e| {
                events.push(format!("{e:?}"))
            })
            .unwrap();

        let item_done = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"/tmp\"}"}}"#.into(),
        };
        client
            .process_sse_event(&item_done, &mut acc, &mut |_| {})
            .unwrap();

        let completed = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.completed","response":{"id":"resp_2","model":"gpt-4.1","status":"completed","output":[{"type":"function_call"}],"usage":{"input_tokens":15,"output_tokens":8}}}"#.into(),
        };
        client
            .process_sse_event(&completed, &mut acc, &mut |_| {})
            .unwrap();

        let response = acc.into_response().unwrap();
        assert_eq!(response.stop.reason, StopReason::ToolUse);
        let tools = response.tool_calls();
        assert_eq!(tools.len(), 1);
    }

    #[test]
    fn test_sse_failed_event() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client = OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        let mut acc = ResponseAccumulator::new();

        let failed = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.failed","response":{"id":"resp_3","status":"failed","error":{"type":"server_error","message":"LLM request failed"}}}"#.into(),
        };
        let err = client
            .process_sse_event(&failed, &mut acc, &mut |_| {})
            .unwrap_err();
        assert!(err.to_string().contains("LLM request failed"));
        match err {
            ProviderError::Reply(body) => {
                assert_eq!(body.origin, crate::reply_error::ErrorOrigin::Stream);
                assert_eq!(body.class, crate::reply_error::ErrorClass::Server);
            }
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    #[test]
    fn test_sse_done_signal() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client = OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        let mut acc = ResponseAccumulator::new();

        let done = crate::sse::SseEvent {
            event_type: "message".into(),
            data: "[DONE]".into(),
        };
        let result = client.process_sse_event(&done, &mut acc, &mut |_| {});
        assert!(result.is_ok());
    }

    #[test]
    fn test_message_conversion_user() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        let request = LlmRequest {
            model: "gpt-4.1".into(),
            system: None,
            messages: vec![
                Message::user("Hello"),
                Message::assistant("Hi there!"),
                Message::user("How are you?"),
            ],
            max_tokens: Some(1024),
            tools: vec![],
            cell_id: None,
            trace_id: None,
            thinking: None,
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, false);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
    }

    #[test]
    fn test_tool_result_conversion() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        let request = LlmRequest {
            model: "gpt-4.1".into(),
            system: None,
            messages: vec![Message::tool_result("call_abc", "file contents", false)],
            max_tokens: Some(1024),
            tools: vec![],
            cell_id: None,
            trace_id: None,
            thinking: None,
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, false);
        let input = body["input"].as_array().unwrap();
        // function_call_output is a top-level input item, not nested in content
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(input[0]["call_id"], "call_abc");
        assert_eq!(input[0]["output"], "file contents");
    }

    #[test]
    fn test_empty_tool_result_conversion_uses_non_empty_placeholder() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        let request = LlmRequest {
            model: "gpt-4.1".into(),
            system: None,
            messages: vec![Message::tool_result("call_empty", "", false)],
            max_tokens: Some(1024),
            tools: vec![],
            cell_id: None,
            trace_id: None,
            thinking: None,
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, false);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(input[0]["call_id"], "call_empty");
        assert_eq!(
            input[0]["output"],
            "[tool completed with no textual output]"
        );
    }

    #[test]
    fn test_multi_turn_tool_use_conversion() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = "http://test".into();

        // Simulate: user asks → assistant calls tool → tool result → next turn
        let request = LlmRequest {
            model: "gpt-5.3-codex".into(),
            system: Some("test".into()),
            messages: vec![
                Message::user("what files?"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Text {
                            text: "Let me check.".into(),
                        },
                        ContentBlock::ToolUse {
                            id: "call_123".into(),
                            name: "list_files".into(),
                            input: serde_json::json!({"dir": "."}),
                        },
                    ],
                },
                Message::tool_result("call_123", "file1.rs\nfile2.rs", false),
            ],
            max_tokens: Some(1024),
            tools: vec![],
            cell_id: None,
            trace_id: None,
            thinking: None,
            context_window: None,
            task_type: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            disable_prompt_cache: false,
            thinking_display: None,
            openai_cyber_access: None,
        };

        let body = client.build_request_body(&request, true);
        let input = body["input"].as_array().unwrap();

        // input[0]: user message
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");

        // input[1]: assistant text (flushed before tool_use)
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[1]["content"][0]["text"], "Let me check.");

        // input[2]: function_call (top-level, not nested)
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_123");
        assert_eq!(input[2]["name"], "list_files");

        // input[3]: function_call_output (top-level, not nested)
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_123");
    }

    #[test]
    fn test_process_sse_event_malformed_json_returns_error() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client = OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        let mut acc = ResponseAccumulator::new();

        let bad_event = crate::sse::SseEvent {
            event_type: "message".into(),
            data: "this is not json".into(),
        };
        let result = client.process_sse_event(&bad_event, &mut acc, &mut |_| {});
        assert!(result.is_err());
    }

    #[test]
    fn test_sse_failed_event_without_response_key() {
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let client = OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        let mut acc = ResponseAccumulator::new();

        let malformed = crate::sse::SseEvent {
            event_type: "message".into(),
            data: r#"{"type":"response.failed"}"#.into(),
        };
        let err = client
            .process_sse_event(&malformed, &mut acc, &mut |_| {})
            .expect_err("response.failed must always return error");
        match err {
            ProviderError::Reply(body) => {
                assert_eq!(body.origin, crate::reply_error::ErrorOrigin::Stream);
                assert_eq!(body.message, "response failed (no details)");
            }
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    #[test]
    fn test_sse_failed_event_with_null_error() {
        let client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey {
                key: "sk-test".into(),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        let mut acc = ResponseAccumulator::new();
        let failed = crate::sse::SseEvent {
            event_type: "message".into(),
            data:
                r#"{"type":"response.failed","response":{"id":"r","status":"failed","error":null}}"#
                    .into(),
        };
        match client.process_sse_event(&failed, &mut acc, &mut |_| {}) {
            Err(ProviderError::Reply(body)) => {
                assert_eq!(body.message, "response failed (no details)")
            }
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    #[test]
    fn test_truncate_error_multibyte_utf8() {
        let text = "错误信息很长很长很长很长很长很长";
        let truncated = truncate_error(text, 10);
        assert!(truncated.ends_with("..."));
        // Must not panic — the important thing is it doesn't crash
    }

    #[tokio::test]
    async fn list_models_parses_response() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let _m = server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(serde_json::json!({
                    "data": [
                        { "id": "gpt-5", "object": "model" },
                        { "id": "gpt-4o", "object": "model" }
                    ]
                }));
        });
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        // Override api_url so list_models hits the mock instead of api.openai.com.
        // The list_models implementation strips the /responses suffix and appends /models,
        // so set api_url to "<server>/v1/responses".
        client.api_url = format!("{}/v1/responses", server.url(""));
        let models =
            <OpenAiCodexClient as crate::provider::LlmProvider>::list_models(&client).await;
        assert!(models.iter().any(|m| m.id == "gpt-5"));
        assert!(models.iter().any(|m| m.id == "gpt-4o"));
    }

    #[tokio::test]
    async fn list_models_chatgpt_oauth_path_swaps_responses_for_models() {
        use httpmock::prelude::*;
        // The ChatGPT backend doesn't have /v1/models — Codex CLI
        // uses the per-product /codex/models route instead.
        let server = MockServer::start();
        let _m = server.mock(|when, then| {
            when.method(GET)
                .path("/backend-api/codex/models")
                .header("chatgpt-account-id", "acct_1");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(serde_json::json!({
                    "data": [
                        { "id": "gpt-5-2025-08-07" },
                        { "id": "gpt-5-mini" }
                    ]
                }));
        });
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        // Mimic the ChatGPT-OAuth state: backend URL + non-empty
        // account_id. The list_models impl branches on the URL.
        client.api_url = format!("{}/backend-api/codex/responses", server.url(""));
        client.account_id = "acct_1".into();
        let models =
            <OpenAiCodexClient as crate::provider::LlmProvider>::list_models(&client).await;
        assert!(models.iter().any(|m| m.id == "gpt-5-2025-08-07"));
        assert!(models.iter().any(|m| m.id == "gpt-5-mini"));
    }

    #[tokio::test]
    async fn list_models_handles_models_field_alternative() {
        use httpmock::prelude::*;
        // Some chatgpt.com responses use `models` instead of `data`;
        // the parser accepts either.
        let server = MockServer::start();
        let _m = server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(serde_json::json!({
                    "models": [{ "id": "gpt-5" }]
                }));
        });
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = format!("{}/backend-api/codex/responses", server.url(""));
        let models =
            <OpenAiCodexClient as crate::provider::LlmProvider>::list_models(&client).await;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-5");
    }

    #[tokio::test]
    async fn list_models_handles_chatgpt_codex_slug_shape() {
        // Production shape (observed live 2026-05): chatgpt.com's
        // `/backend-api/codex/models` returns a `models` array of
        // rich objects keyed on `slug`, not `id`. Each entry has
        // dozens of metadata fields (context window, supported
        // reasoning levels, etc.); we only need the slug.
        use httpmock::prelude::*;
        let server = MockServer::start();
        let _m = server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(serde_json::json!({
                    "models": [
                        {
                            "slug": "gpt-5.2",
                            "display_name": "gpt-5.2",
                            "context_window": 272000,
                            "default_reasoning_level": "medium"
                        },
                        {
                            "slug": "gpt-5-mini",
                            "display_name": "gpt-5-mini",
                            "context_window": 128000
                        }
                    ]
                }));
        });
        let creds = AuthCredentials::ApiKey {
            key: "sk-test".into(),
        };
        let mut client =
            OpenAiCodexClient::new(creds, None, Arc::new(rupu_netflow::NullSink)).unwrap();
        client.api_url = format!("{}/backend-api/codex/responses", server.url(""));
        let models =
            <OpenAiCodexClient as crate::provider::LlmProvider>::list_models(&client).await;
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gpt-5.2", "gpt-5-mini"]);
    }

    #[test]
    fn extract_model_ids_handles_all_known_shapes() {
        // Top-level array of strings.
        let v = serde_json::json!(["gpt-5", "gpt-5-mini"]);
        assert_eq!(extract_model_ids(&v), vec!["gpt-5", "gpt-5-mini"]);

        // Top-level array of objects with `id`.
        let v = serde_json::json!([{"id":"gpt-5"}, {"id":"gpt-5-mini"}]);
        assert_eq!(extract_model_ids(&v), vec!["gpt-5", "gpt-5-mini"]);

        // `data` array (api.openai.com shape).
        let v = serde_json::json!({"data":[{"id":"gpt-5"},{"id":"gpt-4o"}]});
        assert_eq!(extract_model_ids(&v), vec!["gpt-5", "gpt-4o"]);

        // `models` array of slug-keyed objects (chatgpt.com 2026-05).
        let v = serde_json::json!({"models":[{"slug":"gpt-5.2"},{"slug":"gpt-5-mini"}]});
        assert_eq!(extract_model_ids(&v), vec!["gpt-5.2", "gpt-5-mini"]);

        // `models` array of strings (defensive).
        let v = serde_json::json!({"models":["gpt-5","gpt-5-mini"]});
        assert_eq!(extract_model_ids(&v), vec!["gpt-5", "gpt-5-mini"]);

        // `id` wins over `slug` when both are present.
        let v = serde_json::json!([{"id":"the-id","slug":"the-slug"}]);
        assert_eq!(extract_model_ids(&v), vec!["the-id"]);

        // Empty / unrecognized shapes return empty.
        assert!(extract_model_ids(&serde_json::json!({})).is_empty());
        assert!(extract_model_ids(&serde_json::json!({"weird":[1,2]})).is_empty());
        assert!(extract_model_ids(&serde_json::json!(null)).is_empty());
    }

    #[test]
    fn build_body_emits_response_format_when_output_format_json() {
        use crate::types::Message;
        let client = OpenAiCodexClient::new(
            crate::auth::AuthCredentials::ApiKey { key: "k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        let request = LlmRequest {
            model: "gpt-5".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            output_format: Some(crate::types::OutputFormat::Json),
            ..Default::default()
        };
        let body = client.build_request_body(&request, false);
        assert_eq!(body["text"]["format"]["type"], "json_object");
    }

    #[test]
    fn build_body_omits_response_format_when_output_format_text() {
        // We treat `text` as the implicit default and intentionally
        // do not emit it — keeps the wire payload identical to the
        // pre-feature shape for the common case.
        use crate::types::Message;
        let client = OpenAiCodexClient::new(
            crate::auth::AuthCredentials::ApiKey { key: "k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        let request = LlmRequest {
            model: "gpt-5".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            output_format: Some(crate::types::OutputFormat::Text),
            ..Default::default()
        };
        let body = client.build_request_body(&request, false);
        assert!(body.get("text").is_none());
    }
}

#[cfg(test)]
mod reasoning_capture_tests {
    use super::*;
    use crate::model_tier::ThinkingLevel;
    use crate::types::Message;

    fn client() -> OpenAiCodexClient {
        OpenAiCodexClient::new(
            crate::auth::AuthCredentials::ApiKey { key: "k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap()
    }

    fn sse(data: &str) -> crate::sse::SseEvent {
        crate::sse::SseEvent {
            event_type: "message".into(),
            data: data.into(),
        }
    }

    /// Close a hand-fed stream with its terminal event.
    fn finish(c: &OpenAiCodexClient, acc: &mut ResponseAccumulator) {
        c.process_sse_event(
            &sse(r#"{"type":"response.completed","response":{"status":"completed"}}"#),
            acc,
            &mut |_| {},
        )
        .unwrap();
    }

    #[test]
    fn request_includes_encrypted_content_and_summary() {
        let request = LlmRequest {
            model: "gpt-5".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            thinking: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let body = client().build_request_body(&request, false);

        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"]),
        );
        // `summary: "auto"` is the analogue of Anthropic's
        // display:"summarized" — without it the summary array comes back
        // empty and the transcript shows nothing readable.
        assert_eq!(body["reasoning"]["summary"], "auto");
        // The existing effort mapping is untouched.
        assert_eq!(body["reasoning"]["effort"], "high");
        // store:false is deliberate (ZDR orgs force it) and unchanged.
        assert_eq!(body["store"], serde_json::json!(false));
    }

    #[test]
    fn request_sets_summary_even_without_explicit_effort() {
        // ThinkingLevel::Auto omits `reasoning.effort` (server default);
        // reasoning capture must not depend on an explicit effort.
        let request = LlmRequest {
            model: "gpt-5".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            thinking: Some(ThinkingLevel::Auto),
            ..Default::default()
        };
        let body = client().build_request_body(&request, false);
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert!(
            body["reasoning"].get("effort").is_none(),
            "Auto must not pin an effort: {}",
            body["reasoning"],
        );
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"]),
        );
    }

    #[test]
    fn request_sets_summary_when_thinking_is_unset() {
        let request = LlmRequest {
            model: "gpt-5".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            thinking: None,
            ..Default::default()
        };
        let body = client().build_request_body(&request, false);
        assert_eq!(body["reasoning"]["summary"], "auto");
    }

    // ---- model-conditional request shape ----
    //
    // `reasoning` / `include` are accepted only by reasoning models. gpt-4.1 is
    // this provider's DEFAULT model (`model_tier.rs`), so sending either key
    // unconditionally 400s every request on the default configuration.

    #[test]
    fn reasoning_model_with_auto_thinking_gets_reasoning_and_include() {
        // `Auto` is the level the agent runner actually sets.
        let request = LlmRequest {
            model: "o3".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            thinking: Some(ThinkingLevel::Auto),
            ..Default::default()
        };
        let body = client().build_request_body(&request, false);
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"]),
        );
    }

    #[test]
    fn non_reasoning_model_without_thinking_gets_no_reasoning_params() {
        // gpt-4.1 + thinking unset is what the orchestrator's step factory
        // sends. Neither key may appear AT ALL — not even as null.
        let request = LlmRequest {
            model: "gpt-4.1".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            thinking: None,
            ..Default::default()
        };
        let body = client().build_request_body(&request, false);
        assert!(
            body.get("reasoning").is_none(),
            "gpt-4.1 must carry no `reasoning` key: {body}",
        );
        assert!(
            body.get("include").is_none(),
            "gpt-4.1 must carry no `include` key: {body}",
        );
    }

    #[test]
    fn non_reasoning_model_ignores_explicit_thinking_level() {
        // A non-reasoning model cannot use `reasoning` regardless of what the
        // agent asked for, so an explicit effort is dropped rather than sent.
        //
        // This is a DELIBERATE behavior change: before the verbatim-replay
        // work, an explicit effort WOULD have been sent to gpt-4.1 — which was
        // already a guaranteed 400 (`unsupported_parameter`), just one only
        // reachable by explicitly setting `thinking`. The gate is on the model,
        // not on `thinking`, precisely so both paths are safe.
        let request = LlmRequest {
            model: "gpt-4.1".into(),
            messages: vec![Message::user("hi")],
            max_tokens: Some(100),
            thinking: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let body = client().build_request_body(&request, false);
        assert!(
            body.get("reasoning").is_none(),
            "explicit effort must not resurrect `reasoning` on gpt-4.1: {body}",
        );
        assert!(
            body.get("include").is_none(),
            "explicit effort must not resurrect `include` on gpt-4.1: {body}",
        );
        // The non-reasoning path still gets max_output_tokens, unchanged.
        assert_eq!(body["max_output_tokens"], 100);
    }

    #[test]
    fn model_supports_reasoning_covers_gpt5_gpt6_and_o_series() {
        for m in [
            "gpt-5",
            "gpt-5.2",
            "gpt-5-mini",
            "gpt-6.1-sol",
            "o1",
            "o3",
            "o4-mini",
        ] {
            assert!(
                model_supports_reasoning(m),
                "{m} should be a reasoning model"
            );
        }
        for m in ["gpt-4.1", "gpt-4.1-mini", "gpt-4o", "gpt-4o-mini", "omni"] {
            assert!(
                !model_supports_reasoning(m),
                "{m} should NOT be a reasoning model",
            );
        }
    }

    #[test]
    fn parse_captures_reasoning_item_verbatim() {
        let output = serde_json::json!([
            {
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "planning"}],
                "encrypted_content": "enc_abc",
            },
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
        ]);
        let json = serde_json::json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": output,
        });

        let resp = parse_response(&json).expect("parse");

        let reasoning: Vec<_> = resp
            .content
            .iter()
            .filter(|b| matches!(b, ContentBlock::Reasoning { .. }))
            .collect();
        assert_eq!(reasoning.len(), 1, "exactly one reasoning block");
        match reasoning[0] {
            ContentBlock::Reasoning {
                text,
                provider,
                model,
                raw,
            } => {
                assert_eq!(text.as_deref(), Some("planning"));
                assert_eq!(provider, PROVIDER_TAG);
                assert_eq!(model, "gpt-5");
                // The FULL original output array, verbatim: both items,
                // encrypted_content and ids intact.
                assert_eq!(raw["output"], output);
            }
            _ => unreachable!(),
        }

        // The ToolUse block is still emitted as today.
        let tools = resp.tool_calls();
        assert_eq!(tools.len(), 1);
        assert_eq!(resp.stop.reason, StopReason::ToolUse);
    }

    #[test]
    fn parse_captures_reasoning_with_empty_summary() {
        // Unverified orgs / summary-less responses: the item is still
        // captured — an unreadable blob is still echo-able, and dropping
        // it would break pairing.
        let output = serde_json::json!([
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "enc_abc"},
        ]);
        let json = serde_json::json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": output,
        });

        let resp = parse_response(&json).expect("parse");
        match &resp.content[0] {
            ContentBlock::Reasoning { text, raw, .. } => {
                assert!(text.is_none(), "no summary text to display");
                assert_eq!(raw["output"], output);
                assert_eq!(raw["output"][0]["encrypted_content"], "enc_abc");
            }
            other => panic!("expected Reasoning at index 0, got {other:?}"),
        }
    }

    #[test]
    fn parse_without_reasoning_items_still_stores_output_for_replay() {
        // Pairing is enforced in BOTH directions ("'function_call' was
        // provided without its required 'reasoning' item"), so a turn's
        // output is stored whenever there are output items at all.
        let output = serde_json::json!([
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
        ]);
        let json = serde_json::json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": output,
        });

        let resp = parse_response(&json).expect("parse");
        match &resp.content[0] {
            ContentBlock::Reasoning { text, raw, .. } => {
                assert!(text.is_none());
                assert_eq!(raw["output"], output);
            }
            other => panic!("expected Reasoning at index 0, got {other:?}"),
        }
        assert_eq!(resp.tool_calls().len(), 1);
    }

    #[test]
    fn parse_with_empty_output_emits_no_reasoning_block() {
        let json = serde_json::json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": [],
        });
        let resp = parse_response(&json).expect("parse");
        assert!(
            !resp
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::Reasoning { .. })),
            "nothing to replay",
        );
    }

    #[test]
    fn parse_unknown_item_types_are_captured_for_replay() {
        // Never filter: an item type we don't model still has to go back
        // on the wire in order, or pairing breaks.
        let output = serde_json::json!([
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "e"},
            {"type": "web_search_call", "id": "ws_1", "status": "completed"},
        ]);
        let json = serde_json::json!({
            "id": "resp_1",
            "model": "gpt-5",
            "status": "completed",
            "output": output,
        });
        let resp = parse_response(&json).expect("parse");
        match &resp.content[0] {
            ContentBlock::Reasoning { raw, .. } => assert_eq!(raw["output"], output),
            other => panic!("expected Reasoning, got {other:?}"),
        }
    }

    #[test]
    fn sse_captures_reasoning_item_from_output_item_done() {
        // THE streaming bug: `encrypted_content` arrives on
        // response.output_item.done for the reasoning item, NOT on the
        // text deltas. output_item.added/done used to be filtered to
        // function_call, dropping the encrypted content entirely.
        let c = client();
        let mut acc = ResponseAccumulator::new();

        c.process_sse_event(
            &sse(r#"{"type":"response.created","response":{"id":"resp_9","model":"gpt-5"}}"#),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();

        c.process_sse_event(
            &sse(
                r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"planning"}],"encrypted_content":"enc_abc"}}"#,
            ),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();

        c.process_sse_event(
            &sse(
                r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"c1","name":"f"}}"#,
            ),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();
        c.process_sse_event(
            &sse(r#"{"type":"response.function_call_arguments.delta","delta":"{}"}"#),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();
        c.process_sse_event(
            &sse(
                r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"f","arguments":"{}"}}"#,
            ),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();

        finish(&c, &mut acc);
        let resp = acc.into_response().expect("response");

        match &resp.content[0] {
            ContentBlock::Reasoning {
                text,
                provider,
                model,
                raw,
            } => {
                assert_eq!(provider, PROVIDER_TAG);
                assert_eq!(model, "gpt-5");
                // Summary came only from the done item, not from deltas.
                assert_eq!(text.as_deref(), Some("planning"));
                assert_eq!(
                    raw["output"],
                    serde_json::json!([
                        {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"planning"}],"encrypted_content":"enc_abc"},
                        {"type":"function_call","id":"fc_1","call_id":"c1","name":"f","arguments":"{}"},
                    ]),
                );
            }
            other => panic!("expected Reasoning at index 0, got {other:?}"),
        }

        // Existing function_call handling stays intact.
        assert_eq!(resp.tool_calls().len(), 1);
    }

    #[test]
    fn sse_emits_reasoning_delta_from_summary_text_delta() {
        let c = client();
        let mut acc = ResponseAccumulator::new();
        let mut events: Vec<StreamEvent> = Vec::new();

        c.process_sse_event(
            &sse(r#"{"type":"response.created","response":{"id":"resp_8","model":"gpt-5"}}"#),
            &mut acc,
            &mut |e| events.push(e),
        )
        .unwrap();
        c.process_sse_event(
            &sse(r#"{"type":"response.reasoning_summary_text.delta","delta":"plan"}"#),
            &mut acc,
            &mut |e| events.push(e),
        )
        .unwrap();
        c.process_sse_event(
            &sse(r#"{"type":"response.reasoning_summary_text.delta","delta":"ning"}"#),
            &mut acc,
            &mut |e| events.push(e),
        )
        .unwrap();

        let deltas: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ReasoningDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec!["plan", "ning"]);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, StreamEvent::TextDelta(_))),
            "reasoning summary must never be emitted as assistant text",
        );
        assert_eq!(acc.text, "", "reasoning must not pollute the text block");
        assert_eq!(acc.reasoning_summary, "planning");
    }

    #[test]
    fn sse_reasoning_summary_deltas_do_not_duplicate_the_done_summary() {
        // Deltas stream the same summary the done item carries whole.
        // Prefer the done item's verbatim summary as the display text.
        let c = client();
        let mut acc = ResponseAccumulator::new();

        c.process_sse_event(
            &sse(r#"{"type":"response.created","response":{"id":"resp_7","model":"gpt-5"}}"#),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();
        c.process_sse_event(
            &sse(r#"{"type":"response.reasoning_summary_text.delta","delta":"planning"}"#),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();
        c.process_sse_event(
            &sse(
                r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"planning"}],"encrypted_content":"e"}}"#,
            ),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();

        finish(&c, &mut acc);
        let resp = acc.into_response().expect("response");
        match &resp.content[0] {
            ContentBlock::Reasoning { text, .. } => {
                assert_eq!(text.as_deref(), Some("planning"));
            }
            other => panic!("expected Reasoning, got {other:?}"),
        }
    }

    #[test]
    fn sse_without_output_items_emits_no_reasoning_block() {
        let c = client();
        let mut acc = ResponseAccumulator::new();
        c.process_sse_event(
            &sse(r#"{"type":"response.created","response":{"id":"resp_6","model":"gpt-5"}}"#),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();
        c.process_sse_event(
            &sse(r#"{"type":"response.output_text.delta","delta":"hi"}"#),
            &mut acc,
            &mut |_| {},
        )
        .unwrap();

        finish(&c, &mut acc);
        let resp = acc.into_response().expect("response");
        assert!(!resp
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Reasoning { .. })),);
        assert_eq!(resp.text(), Some("hi"));
    }

    // ---- Task 2: replay reasoning items into `input` ----

    /// The stored output items for an assistant turn that called one tool:
    /// a reasoning item immediately followed by its function_call, exactly as
    /// the Responses API emitted them.
    fn stored_output() -> serde_json::Value {
        serde_json::json!([
            {
                "type": "reasoning",
                "id": "rs_1",
                "encrypted_content": "enc_abc",
                "summary": [],
            },
            {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "c1",
                "name": "f",
                "arguments": "{}",
            },
        ])
    }

    /// An assistant turn as Task 1's parse produces it: the verbatim replay
    /// block plus the ToolUse block rupu uses for dispatch.
    fn replay_turn(raw: serde_json::Value) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    text: None,
                    provider: PROVIDER_TAG.to_string(),
                    model: "gpt-5".to_string(),
                    raw,
                },
                ContentBlock::ToolUse {
                    id: "c1".to_string(),
                    name: "f".to_string(),
                    input: serde_json::json!({}),
                },
            ],
        }
    }

    fn request_with(messages: Vec<Message>) -> LlmRequest {
        LlmRequest {
            model: "gpt-5".into(),
            messages,
            max_tokens: Some(100),
            ..Default::default()
        }
    }

    #[test]
    fn unset_max_tokens_omits_max_output_tokens() {
        let client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        let mut r = request_with(vec![Message::user("hi")]);
        r.model = "o4-mini".into(); // not gated like gpt-5.x
        r.max_tokens = None;
        assert!(client
            .build_request_body(&r, false)
            .get("max_output_tokens")
            .is_none());
        r.max_tokens = Some(900);
        assert_eq!(
            client.build_request_body(&r, false)["max_output_tokens"],
            900
        );
    }

    /// The `gpt-5` gate: those models reject `max_output_tokens`, so even an
    /// explicit pin must not reach the wire.
    #[test]
    fn gpt5_omits_max_output_tokens_even_when_a_cap_is_pinned() {
        let client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        for model in ["gpt-5", "gpt-5.4", "gpt-5-mini"] {
            let mut r = request_with(vec![Message::user("hi")]);
            r.model = model.into();
            r.max_tokens = Some(900);
            assert!(
                client
                    .build_request_body(&r, false)
                    .get("max_output_tokens")
                    .is_none(),
                "{model} must not send max_output_tokens"
            );
        }
    }

    #[test]
    fn assistant_turn_replays_stored_output_items_verbatim() {
        let request = request_with(vec![
            Message::user("go"),
            replay_turn(serde_json::json!({ "output": stored_output() })),
        ]);
        let body = client().build_request_body(&request, false);
        let input = body["input"].as_array().expect("input array");

        // The user message, then both stored items verbatim.
        assert_eq!(input.len(), 3, "input items: {input:#?}");
        assert_eq!(input[1], stored_output()[0]);
        assert_eq!(input[2], stored_output()[1]);
        // encrypted_content survived the round trip.
        assert_eq!(input[1]["encrypted_content"], "enc_abc");

        // The ToolUse block must NOT be rebuilt on top of the replay, or the
        // function_call would be sent twice.
        let function_calls = input
            .iter()
            .filter(|i| i["type"] == "function_call")
            .count();
        assert_eq!(function_calls, 1, "function_call must not be duplicated");
    }

    #[test]
    fn replay_keeps_reasoning_adjacent_to_its_function_call() {
        // The Responses API 400s in BOTH directions on a broken pairing, so
        // the reasoning item must immediately precede its function_call
        // exactly as the server emitted it.
        let request = request_with(vec![
            Message::user("go"),
            replay_turn(serde_json::json!({ "output": stored_output() })),
        ]);
        let body = client().build_request_body(&request, false);
        let input = body["input"].as_array().expect("input array");

        let rs = input
            .iter()
            .position(|i| i["type"] == "reasoning")
            .expect("reasoning item present");
        let fc = input
            .iter()
            .position(|i| i["type"] == "function_call")
            .expect("function_call item present");
        assert_eq!(
            fc,
            rs + 1,
            "reasoning must immediately precede function_call"
        );
    }

    #[test]
    fn replay_preserves_item_ids() {
        // The pairing errors are expressed in terms of item IDs
        // ("Item 'rs_...' ..."), so IDs must survive verbatim.
        let request = request_with(vec![replay_turn(
            serde_json::json!({ "output": stored_output() }),
        )]);
        let body = client().build_request_body(&request, false);
        let input = body["input"].as_array().expect("input array");

        assert_eq!(input[0]["id"], "rs_1");
        assert_eq!(input[1]["id"], "fc_1");
        assert_eq!(input[1]["call_id"], "c1");
    }

    #[test]
    fn falls_back_to_rebuild_without_reasoning_block() {
        // Backward compat: today's body, unchanged.
        let request = request_with(vec![
            Message::user("go"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "calling".into(),
                    },
                    ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "f".into(),
                        input: serde_json::json!({"a": 1}),
                    },
                ],
            },
        ]);
        let body = client().build_request_body(&request, false);
        let input = body["input"].as_array().expect("input array");

        assert_eq!(input.len(), 3);
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["text"], "calling");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "c1");
        assert_eq!(input[2]["arguments"], "{\"a\":1}");
    }

    #[test]
    fn fallback_and_unknown_blocks_are_absent_from_body() {
        let request = request_with(vec![
            Message::user("go"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Fallback {
                        from_model: "a".into(),
                        to_model: "b".into(),
                    },
                    ContentBlock::Unknown {
                        provider: None,
                        raw: serde_json::json!({"type": "x"}),
                    },
                    ContentBlock::Text {
                        text: "calling".into(),
                    },
                ],
            },
        ]);
        let body = client().build_request_body(&request, false);
        let text = body.to_string();
        assert!(!text.contains("fallback"), "{text}");
        assert!(!text.contains("\"x\""), "{text}");
        let input = body["input"].as_array().expect("input array");
        assert_eq!(input.len(), 2);
        assert_eq!(input[1]["content"][0]["text"], "calling");
    }

    #[test]
    fn foreign_provider_reasoning_is_not_replayed() {
        // `openai_chat` is Plan 3's chat-completions tag: same vendor, a
        // DIFFERENT wire format. It must never cross into the Responses API.
        for foreign in ["anthropic", "openai_chat", "google_gemini"] {
            let mut turn = replay_turn(serde_json::json!({ "output": stored_output() }));
            if let ContentBlock::Reasoning { provider, .. } = &mut turn.content[0] {
                *provider = foreign.to_string();
            }
            let request = request_with(vec![turn]);
            let body = client().build_request_body(&request, false);
            let input = body["input"].as_array().expect("input array");

            // Rebuilt from blocks: just the function_call, no replayed items.
            assert_eq!(input.len(), 1, "{foreign}: {input:#?}");
            assert_eq!(input[0]["type"], "function_call");
            assert!(
                !input.iter().any(|i| i["type"] == "reasoning"),
                "{foreign}: foreign reasoning must not be replayed"
            );
        }
    }

    #[test]
    fn malformed_raw_falls_back_to_rebuild() {
        // raw missing "output", "output" not an array, and an empty array.
        for raw in [
            serde_json::json!({}),
            serde_json::json!({ "output": "not-an-array" }),
            serde_json::json!({ "output": [] }),
        ] {
            let request = request_with(vec![replay_turn(raw.clone())]);
            let body = client().build_request_body(&request, false);
            let input = body["input"].as_array().expect("input array");

            assert_eq!(input.len(), 1, "raw {raw}: {input:#?}");
            assert_eq!(input[0]["type"], "function_call");
            assert_eq!(input[0]["call_id"], "c1");
        }
    }

    #[test]
    fn internal_fields_never_reach_the_wire() {
        let request = request_with(vec![replay_turn(
            serde_json::json!({ "output": stored_output() }),
        )]);
        let body = client().build_request_body(&request, false);
        let wire = serde_json::to_string(&body).expect("serialize");

        // No internal ContentBlock plumbing leaks into the request.
        assert!(!wire.contains("\"provider\""), "{wire}");
        assert!(!wire.contains("\"raw\""), "{wire}");
        // "model" is a legitimate top-level request field, but the Reasoning
        // block's own model must not ride along inside an input item.
        for item in body["input"].as_array().expect("input array") {
            assert!(item.get("provider").is_none(), "{item}");
            assert!(item.get("raw").is_none(), "{item}");
            assert!(item.get("model").is_none(), "{item}");
        }
    }

    /// End-to-end: real SSE capture → real `build_request_body` replay.
    ///
    /// This guards the SEAM between capture (Task 1) and replay (Task 2). Every
    /// other test on either side hand-builds the value at the boundary, so the
    /// two halves could drift apart while staying green.
    ///
    /// Replay is all-or-nothing per turn — the `continue` skips the rebuild for
    /// `Text` blocks too — so correctness depends entirely on the capture
    /// storing the WHOLE output array, `message` item included. Narrowing the
    /// `output_item.done` arm to `reasoning | function_call` (a plausible "only
    /// capture what we need" cleanup) would silently erase the model's own
    /// prior answers from history: no 400, no error, no other test failing.
    /// This one fails.
    ///
    /// Streaming is the live path — `parse_response` is `#[allow(dead_code)]`
    /// — so this composes through `process_sse_event`.
    #[test]
    fn sse_capture_composes_into_verbatim_replay() {
        let c = client();
        let mut acc = ResponseAccumulator::new();

        // A realistic turn: a text message, then reasoning, then a tool call.
        let message_item = serde_json::json!({
            "type": "message",
            "id": "msg_1",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "on it", "annotations": []}],
        });
        let reasoning_item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{"type": "summary_text", "text": "planning"}],
            "encrypted_content": "enc_abc",
        });
        let function_call_item = serde_json::json!({
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call_xyz",
            "name": "f",
            "arguments": "{\"a\":1}",
        });

        for ev in [
            serde_json::json!({"type": "response.created",
                "response": {"id": "resp_1", "model": "gpt-5"}}),
            serde_json::json!({"type": "response.output_item.added", "item": message_item}),
            serde_json::json!({"type": "response.output_text.delta", "delta": "on it"}),
            serde_json::json!({"type": "response.output_item.done", "item": message_item}),
            serde_json::json!({"type": "response.output_item.done", "item": reasoning_item}),
            serde_json::json!({"type": "response.output_item.added", "item": function_call_item}),
            serde_json::json!({"type": "response.function_call_arguments.delta",
                "delta": "{\"a\":1}"}),
            serde_json::json!({"type": "response.output_item.done", "item": function_call_item}),
        ] {
            c.process_sse_event(&sse(&ev.to_string()), &mut acc, &mut |_| {})
                .expect("sse event");
        }

        // The captured content goes STRAIGHT into the next request — no
        // hand-building. This is the seam under test.
        finish(&c, &mut acc);
        let response = acc.into_response().expect("response");
        let request = request_with(vec![
            Message::user("go"),
            Message {
                role: Role::Assistant,
                content: response.content,
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_xyz".into(),
                    content: "done".into(),
                    is_error: false,
                }],
            },
        ]);
        let body = c.build_request_body(&request, true);
        let input = body["input"].as_array().expect("input array");

        // user, [message, reasoning, function_call] verbatim, function_call_output.
        assert_eq!(input.len(), 5, "input items: {input:#?}");
        assert_eq!(input[1], message_item, "message item must replay verbatim");
        assert_eq!(
            input[2], reasoning_item,
            "reasoning item must replay verbatim"
        );
        assert_eq!(
            input[3], function_call_item,
            "function_call item must replay verbatim",
        );

        // Ids and the opaque blob survive the round trip intact.
        assert_eq!(input[2]["encrypted_content"], "enc_abc");
        assert_eq!(input[3]["call_id"], "call_xyz");
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["call_id"], "call_xyz");

        // The rebuild must not fire on top of the replay.
        assert_eq!(
            input
                .iter()
                .filter(|i| i["type"] == "function_call")
                .count(),
            1,
            "function_call must not be duplicated: {input:#?}",
        );
    }
}

#[cfg(test)]
mod tuning_tests {
    use super::*;

    // ── [providers.openai] tuning (ISSUES.md I-9 / I-12) ─────────────────

    #[test]
    fn organization_header_only_applies_to_the_platform_api() {
        assert_eq!(
            organization_header("https://api.openai.com/v1/responses", Some("org-abc123")),
            Some("org-abc123".to_string())
        );
        // ChatGPT-subscription endpoint is account-scoped, not org-scoped.
        assert_eq!(
            organization_header(
                "https://chatgpt.com/backend-api/codex/responses",
                Some("org-abc123")
            ),
            None
        );
        assert_eq!(
            organization_header("https://api.openai.com/v1/responses", None),
            None
        );
        assert_eq!(
            organization_header("https://api.openai.com/v1/responses", Some("   ")),
            None
        );
    }

    #[test]
    fn configured_org_id_lands_on_the_outgoing_request_headers() {
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey {
                key: "sk-test".into(),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap()
        .with_tuning(&crate::tuning::ProviderTuning {
            org_id: Some("org-abc123".into()),
            ..crate::tuning::ProviderTuning::for_provider("openai")
        });
        client.api_url = "https://api.openai.com/v1/responses".into();
        let headers = client.build_headers().expect("headers");
        assert_eq!(
            headers
                .get("OpenAI-Organization")
                .map(|v| v.to_str().unwrap()),
            Some("org-abc123")
        );

        // Without the config key the header is absent — no empty header shipped.
        let client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey {
                key: "sk-test".into(),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        assert!(client
            .build_headers()
            .unwrap()
            .get("OpenAI-Organization")
            .is_none());
    }
}

#[cfg(test)]
mod fetch_models_tests {
    use super::*;
    use crate::provider_id::ProviderId;

    #[test]
    fn listing_excludes_explicitly_hidden_models_and_keeps_legacy_entries() {
        let raw = serde_json::json!({"models": [
            {"slug": "second", "visibility": "list", "context_window": 1000},
            {"slug": "hidden", "visibility": "hide"},
            {"slug": "first", "visibility": "list"},
            {"slug": "legacy"},
            "legacy-string"
        ]});
        for api_key_mode in [false, true] {
            let models = models_from_listing(&raw, api_key_mode, ProviderId::OpenaiCodex).unwrap();
            assert_eq!(
                models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
                ["second", "first", "legacy", "legacy-string"]
            );
            assert_eq!(models[0].context_window, 950);
        }
        assert_eq!(
            extract_model_ids(&raw),
            ["second", "first", "legacy", "legacy-string"]
        );
    }

    #[tokio::test]
    async fn oauth_catalog_version_gate_keeps_the_selected_custom_endpoint() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let obsolete = server.mock(|when, then| {
            when.method(GET)
                .path("/backend-api/codex/models")
                .query_param("client_version", "0.50.0");
            then.status(200)
                .json_body(serde_json::json!({"models": []}));
        });
        let current = server.mock(|when, then| {
            when.method(GET)
                .path("/backend-api/codex/models")
                .query_param("client_version", "0.166.0")
                .header("Authorization", "Bearer selected-token")
                .header("chatgpt-account-id", "selected-account");
            then.status(200).json_body(serde_json::json!({"models": [
                {"slug": "current", "visibility": "list"},
                {"slug": "hidden", "visibility": "hide"}
            ]}));
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::OAuth {
                access: "selected-token".into(),
                refresh: String::new(),
                expires: u64::MAX,
                extra: HashMap::from([
                    ("account_id".into(), serde_json::json!("selected-account")),
                    (
                        "api_url".into(),
                        serde_json::json!(server.url("/backend-api/codex/responses")),
                    ),
                ]),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["current"]
        );
        let listed =
            <OpenAiCodexClient as crate::provider::LlmProvider>::list_models(&client).await;
        assert_eq!(
            listed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["current"]
        );
        current.assert_hits(2);
        obsolete.assert_hits(0);
    }

    #[test]
    fn codex_input_limit_applies_effective_percent() {
        let e = serde_json::json!({ "slug": "a", "context_window": 272000, "effective_context_window_percent": 95 });
        assert_eq!(codex_input_limit(&e), 258_400);
    }

    #[test]
    fn codex_input_limit_defaults_percent_to_95_and_falls_back_to_max_window() {
        assert_eq!(
            codex_input_limit(&serde_json::json!({ "context_window": 100000 })),
            95_000
        );
        assert_eq!(
            codex_input_limit(&serde_json::json!({ "max_context_window": 200000 })),
            190_000
        );
        assert_eq!(codex_input_limit(&serde_json::json!({ "slug": "x" })), 0);
    }

    #[test]
    fn codex_input_limit_does_not_overflow_on_an_absurd_window() {
        // `window * pct` would wrap (release) or panic (debug) in u64; the
        // saturating multiply keeps the result clamped to u32::MAX instead.
        for window in [u64::MAX, u64::MAX / 50, 1u64 << 63] {
            for pct in [95u64, 100] {
                let e = serde_json::json!({
                    "context_window": window,
                    "effective_context_window_percent": pct
                });
                assert_eq!(codex_input_limit(&e), u32::MAX, "window={window} pct={pct}");
            }
        }
        let e = serde_json::json!({ "max_context_window": u64::MAX });
        assert_eq!(codex_input_limit(&e), u32::MAX);
    }

    #[test]
    fn listing_filters_supported_in_api_only_in_api_key_mode() {
        let v = serde_json::json!({ "models": [
            { "slug": "m-api", "context_window": 1000, "supported_in_api": true },
            { "slug": "m-app", "context_window": 1000, "supported_in_api": false }
        ]});
        let ids = |ms: Result<Vec<crate::model_pool::ModelInfo>, ProviderError>| {
            ms.unwrap().into_iter().map(|m| m.id).collect::<Vec<_>>()
        };
        assert_eq!(
            ids(models_from_listing(&v, true, ProviderId::OpenaiCodex)),
            ["m-api"]
        );
        assert_eq!(
            ids(models_from_listing(&v, false, ProviderId::OpenaiCodex)),
            ["m-api", "m-app"]
        );
    }

    #[tokio::test]
    async fn fetch_models_oauth_backend_reads_limits() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let m = server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models").header("chatgpt-account-id", "acct-1");
            then.status(200).json_body(serde_json::json!({ "models": [
                { "slug": "gpt-test-1", "context_window": 272000, "max_context_window": 872000, "effective_context_window_percent": 95 }
            ]}));
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "t".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.api_url = format!("{}/backend-api/codex/responses", server.url(""));
        client.account_id = "acct-1".into();
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        m.assert();
        assert_eq!(models[0].id, "gpt-test-1");
        assert_eq!(
            (models[0].context_window, models[0].max_output_tokens),
            (258_400, 0)
        );
    }

    #[tokio::test]
    async fn fetch_models_api_key_tries_codex_backend_first() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let backend = server.mock(|when, then| {
            when.method(GET)
                .path("/backend-api/codex/models")
                .header("authorization", "Bearer sk-k");
            then.status(200).json_body(serde_json::json!({ "models": [
                { "slug": "gpt-api", "context_window": 200000, "supported_in_api": true },
                { "slug": "gpt-app-only", "context_window": 200000, "supported_in_api": false }
            ]}));
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "sk-k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.api_url = format!("{}/v1/responses", server.url(""));
        client.chatgpt_models_url = format!(
            "{}?{}",
            server.url("/backend-api/codex/models"),
            prod_catalog_query()
        );
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        backend.assert();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["gpt-api"]
        );
        assert_eq!(models[0].context_window, 190_000);
    }

    #[tokio::test]
    async fn fetch_models_api_key_falls_back_to_v1_models_ids() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(401);
        });
        let public = server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(200)
                .json_body(serde_json::json!({ "data": [{ "id": "gpt-plain" }] }));
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "sk-k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.api_url = format!("{}/v1/responses", server.url(""));
        client.chatgpt_models_url = format!(
            "{}?{}",
            server.url("/backend-api/codex/models"),
            prod_catalog_query()
        );
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        public.assert();
        assert_eq!(models[0].id, "gpt-plain");
        assert_eq!(models[0].context_window, 0);
    }

    /// API-key path: the chatgpt.com catalog attempt has its own short
    /// timeout, so a hanging catalog still leaves the ids-only `/v1/models`
    /// fallback time to run inside the caller's overall 10s listing budget.
    #[tokio::test]
    async fn fetch_models_api_key_falls_back_when_the_catalog_hangs() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200)
                .delay(std::time::Duration::from_secs(2))
                .json_body(serde_json::json!({ "models": [
                    { "slug": "gpt-api", "context_window": 200000, "supported_in_api": true }
                ]}));
        });
        let public = server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(200)
                .json_body(serde_json::json!({ "data": [{ "id": "gpt-plain" }] }));
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "sk-k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.api_url = format!("{}/v1/responses", server.url(""));
        client.chatgpt_models_url = format!(
            "{}?{}",
            server.url("/backend-api/codex/models"),
            prod_catalog_query()
        );
        client.catalog_attempt_timeout = std::time::Duration::from_millis(100);
        let started = std::time::Instant::now();
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1500),
            "the catalog attempt was cut off, not waited out"
        );
        public.assert();
        assert_eq!(models[0].id, "gpt-plain");
    }

    /// A token refresh started by a call that is then dropped (a listing
    /// timeout, a pause) must still persist the rotated token — the old
    /// refresh token is already invalidated. The refresh runs as its own
    /// task, so it finishes and persists after the caller is gone.
    #[tokio::test]
    async fn an_abandoned_token_refresh_still_persists_the_rotated_token() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let token = server.mock(|when, then| {
            when.method(POST).path("/oauth/token");
            then.status(200)
                .delay(std::time::Duration::from_millis(300))
                .json_body(serde_json::json!({
                    "access_token": "access-2",
                    "refresh_token": "refresh-2",
                    "expires_in": 3600
                }));
        });
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::OAuth {
                access: "access-1".into(),
                refresh: "refresh-1".into(),
                expires: 1, // long expired (0 means "no expiry info")
                extra: std::collections::HashMap::new(),
            },
            Some(path.clone()),
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.token_url = server.url("/oauth/token");
        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client),
        )
        .await;
        assert!(
            dropped.is_err(),
            "the caller gave up mid-refresh: {dropped:?}"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !std::fs::read_to_string(&path).is_ok_and(|s| s.contains("refresh-2"))
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        token.assert_hits(1);
        let saved = std::fs::read_to_string(&path).expect("the refresh persisted");
        assert!(
            saved.contains("refresh-2") && saved.contains("access-2"),
            "{saved}"
        );
    }

    /// A client left behind by a dropped call adopts the refresh still in
    /// flight on its next call instead of starting a second one with the
    /// rotated-out refresh token (`invalid_grant`; reuse can revoke the
    /// grant).
    #[tokio::test]
    async fn a_reused_client_adopts_the_refresh_in_flight() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let token = server.mock(|when, then| {
            when.method(POST).path("/oauth/token");
            then.status(200)
                .delay(std::time::Duration::from_millis(300))
                .json_body(serde_json::json!({
                    "access_token": "access-2",
                    "refresh_token": "refresh-2",
                    "expires_in": 3600
                }));
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::OAuth {
                access: "access-1".into(),
                refresh: "refresh-1".into(),
                expires: 1, // long expired
                extra: std::collections::HashMap::new(),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.token_url = server.url("/oauth/token");
        client.api_url = format!("{}/v1/responses", server.url(""));
        client.chatgpt_models_url = server.url("/backend-api/codex/models");
        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client),
        )
        .await;
        assert!(dropped.is_err(), "dropped mid-refresh");
        let _ =
            <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client).await;
        token.assert_hits(1);
        assert_eq!(client.access_token, "access-2");
        assert_eq!(client.refresh_token, "refresh-2");
    }

    /// An adopted refresh is checked like any other token: one that
    /// finished long ago on an idle client (or was issued short-lived) may
    /// already be expired, and must be refreshed again rather than sent.
    #[tokio::test]
    async fn an_adopted_refresh_that_is_already_expired_is_refreshed_again() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let first = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/token")
                .body_contains("refresh-1");
            then.status(200)
                .delay(std::time::Duration::from_millis(300))
                // Already inside the 5-minute expiry buffer when it lands.
                .json_body(serde_json::json!({
                    "access_token": "access-2",
                    "refresh_token": "refresh-2",
                    "expires_in": 1
                }));
        });
        let second = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/token")
                .body_contains("refresh-2");
            then.status(200).json_body(serde_json::json!({
                "access_token": "access-3",
                "refresh_token": "refresh-3",
                "expires_in": 3600
            }));
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::OAuth {
                access: "access-1".into(),
                refresh: "refresh-1".into(),
                expires: 1,
                extra: std::collections::HashMap::new(),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.token_url = server.url("/oauth/token");
        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            client.ensure_valid_token(),
        )
        .await;
        assert!(dropped.is_err(), "dropped mid-refresh");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        client.ensure_valid_token().await.unwrap();
        first.assert_hits(1);
        second.assert_hits(1);
        assert_eq!(client.access_token, "access-3");
    }

    /// An OAuthRefresher that records the stale refresh token it was handed
    /// and returns a fixed fresh credential.
    struct FakeRefresher {
        seen: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::credential_writes::OAuthRefresher for FakeRefresher {
        async fn refresh(&self, stale: AuthCredentials) -> Result<AuthCredentials, ProviderError> {
            if let AuthCredentials::OAuth { refresh, .. } = &stale {
                self.seen.lock().unwrap().push(refresh.clone());
            }
            Ok(AuthCredentials::OAuth {
                access: "access-9".into(),
                refresh: "refresh-9".into(),
                expires: u64::MAX / 2,
                extra: Default::default(),
            })
        }
    }

    /// With a refresher (the store that owns the credential), the client
    /// hands its refresh over — so the rotation is persisted under the
    /// store's lock — and never calls the token endpoint itself.
    #[tokio::test]
    async fn a_client_with_a_refresher_hands_it_the_refresh() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let own = server.mock(|when, then| {
            when.method(POST);
            then.status(200)
                .json_body(serde_json::json!({ "access_token": "own" }));
        });
        let refresher = std::sync::Arc::new(FakeRefresher {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::OAuth {
                access: "access-1".into(),
                refresh: "refresh-1".into(),
                expires: 1,
                extra: std::collections::HashMap::new(),
            },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap()
        .with_oauth_refresher(Some(refresher.clone()));
        client.token_url = server.url("/oauth/token");
        client.ensure_valid_token().await.unwrap();
        own.assert_hits(0);
        assert_eq!(
            *refresher.seen.lock().unwrap(),
            vec!["refresh-1".to_string()]
        );
        assert_eq!(client.access_token, "access-9");
        assert_eq!(client.refresh_token, "refresh-9");
    }

    #[test]
    fn the_catalog_attempt_timeout_defaults_to_3s() {
        assert_eq!(
            CODEX_CATALOG_ATTEMPT_TIMEOUT,
            std::time::Duration::from_secs(3)
        );
        let client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "sk-k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        assert_eq!(
            client.catalog_attempt_timeout,
            CODEX_CATALOG_ATTEMPT_TIMEOUT
        );
    }

    #[tokio::test]
    async fn fetch_models_errors_when_both_listings_fail() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let catalog = server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(500);
        });
        let public = server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(500);
        });
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "sk-k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.api_url = format!("{}/v1/responses", server.url(""));
        client.chatgpt_models_url = server.url("/backend-api/codex/models");
        let err = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap_err();
        // Both endpoints were tried, once each.
        catalog.assert_hits(1);
        public.assert_hits(1);
        // The public `/v1/models` failure is the one reported.
        assert!(err.status() == Some(500), "{err:?}");
    }

    // ── review fixes: shapes, decode errors, fallback, production URL ─────

    /// The query string the production catalog URL carries — tests build
    /// their mock URLs from it so they track the real constant.
    fn prod_catalog_query() -> String {
        format!("client_version={CODEX_MODELS_CLIENT_VERSION}")
    }

    fn oauth_backend_client(server: &httpmock::MockServer) -> OpenAiCodexClient {
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "t".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.api_url = format!("{}/backend-api/codex/responses", server.url(""));
        client.account_id = "acct-1".into();
        client
    }

    fn api_key_client(server: &httpmock::MockServer) -> OpenAiCodexClient {
        let mut client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "sk-k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        client.api_url = format!("{}/v1/responses", server.url(""));
        client.chatgpt_models_url = format!(
            "{}?{}",
            server.url("/backend-api/codex/models"),
            prod_catalog_query()
        );
        client
    }

    #[test]
    fn production_catalog_url_and_default_carry_client_version() {
        assert_eq!(
            codex_models_url(CODEX_BACKEND_URL),
            "https://chatgpt.com/backend-api/codex/models?client_version=0.166.0"
        );
        let client = OpenAiCodexClient::new(
            AuthCredentials::ApiKey { key: "sk-k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap();
        assert_eq!(
            client.chatgpt_models_url,
            codex_models_url(CODEX_BACKEND_URL)
        );
    }

    #[tokio::test]
    async fn catalog_requests_carry_client_version_on_both_paths() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        // ChatGPT OAuth path: URL derived from `api_url`.
        let oauth = server.mock(|when, then| {
            when.method(GET)
                .path("/backend-api/codex/models")
                .query_param("client_version", "0.166.0");
            then.status(200).json_body(
                serde_json::json!({ "models": [{ "slug": "gpt-q", "context_window": 1000 }] }),
            );
        });
        let mut client = oauth_backend_client(&server);
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        oauth.assert_hits(1);
        assert_eq!(models[0].id, "gpt-q");

        // API-key path: the `chatgpt_models_url` built from the production
        // constant's query.
        let server = MockServer::start();
        let backend = server.mock(|when, then| {
            when.method(GET)
                .path("/backend-api/codex/models")
                .query_param("client_version", "0.166.0");
            then.status(200).json_body(
                serde_json::json!({ "models": [{ "slug": "gpt-r", "context_window": 1000 }] }),
            );
        });
        let mut client = api_key_client(&server);
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        backend.assert_hits(1);
        assert_eq!(models[0].id, "gpt-r");
    }

    #[tokio::test]
    async fn fetch_models_models_array_of_strings_yields_ids_with_zero_limits() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200)
                .json_body(serde_json::json!({ "models": ["gpt-s-1", "gpt-s-2"] }));
        });
        let mut client = oauth_backend_client(&server);
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["gpt-s-1", "gpt-s-2"]
        );
        assert!(models
            .iter()
            .all(|m| m.context_window == 0 && m.max_output_tokens == 0));
    }

    /// A 200 that is valid JSON but has no model list at all must be an
    /// error — never `Ok(vec![])`, which reads as "this account has no
    /// models".
    #[tokio::test]
    async fn fetch_models_unrecognized_shape_is_an_error_not_an_empty_catalog() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200)
                .json_body(serde_json::json!({ "weird": 1 }));
        });
        let mut client = oauth_backend_client(&server);
        let err = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Json(_)), "{err:?}");
    }

    /// A genuinely empty listing is still an empty catalog (the server said
    /// so), distinct from the unrecognized shape above.
    #[tokio::test]
    async fn fetch_models_empty_models_array_is_an_empty_catalog() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200)
                .json_body(serde_json::json!({ "models": [] }));
        });
        let mut client = oauth_backend_client(&server);
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        assert!(models.is_empty());
    }

    /// `id` wins over `slug` — the same order `extract_model_ids` uses.
    #[tokio::test]
    async fn fetch_models_probes_id_before_slug() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200).json_body(serde_json::json!({ "models": [
                { "id": "the-id", "slug": "the-slug", "context_window": 1000 }
            ]}));
        });
        let mut client = oauth_backend_client(&server);
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        assert_eq!(models[0].id, "the-id");
        assert_eq!(models[0].context_window, 950);
    }

    #[tokio::test]
    async fn fetch_models_non_json_body_is_a_json_error() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200).body("not json");
        });
        let mut client = oauth_backend_client(&server);
        let err = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::Json(_)), "{err:?}");
    }

    /// The catalog answers 200 but every entry is `supported_in_api: false`:
    /// nothing usable with an API key, so fall back to the public listing.
    #[tokio::test]
    async fn fetch_models_api_key_falls_back_when_every_catalog_entry_is_filtered() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let backend = server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200).json_body(serde_json::json!({ "models": [
                { "slug": "app-only-1", "context_window": 1000, "supported_in_api": false },
                { "slug": "app-only-2", "context_window": 1000, "supported_in_api": false }
            ]}));
        });
        let public = server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(200)
                .json_body(serde_json::json!({ "data": [{ "id": "gpt-plain" }] }));
        });
        let mut client = api_key_client(&server);
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        backend.assert_hits(1);
        public.assert_hits(1);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["gpt-plain"]
        );
        assert_eq!(models[0].context_window, 0);
    }

    /// An unrecognized catalog shape with an API key also falls back (the
    /// error is logged at debug), rather than surfacing or returning empty.
    #[tokio::test]
    async fn fetch_models_api_key_falls_back_when_the_catalog_shape_is_unrecognized() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/backend-api/codex/models");
            then.status(200)
                .json_body(serde_json::json!({ "weird": 1 }));
        });
        let public = server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(200)
                .json_body(serde_json::json!({ "data": [{ "id": "gpt-plain" }] }));
        });
        let mut client = api_key_client(&server);
        let models = <OpenAiCodexClient as crate::provider::LlmProvider>::fetch_models(&mut client)
            .await
            .unwrap();
        public.assert_hits(1);
        assert_eq!(models[0].id, "gpt-plain");
    }

    /// An empty-string entry is not a model id: skipped, in both the
    /// limit-carrying `models_from_listing` and the id-only
    /// `extract_model_ids`, for every container shape.
    #[test]
    fn empty_string_entries_are_not_model_ids() {
        let pid = ProviderId::OpenaiCodex;
        for v in [
            serde_json::json!({ "models": ["", "gpt-x"] }),
            serde_json::json!({ "data": ["", "gpt-x"] }),
            serde_json::json!(["", "gpt-x"]),
            // An object whose every id field is empty is skipped too.
            serde_json::json!({ "models": [{ "id": "", "slug": "" }, "gpt-x"] }),
        ] {
            let ids: Vec<String> = models_from_listing(&v, false, pid)
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect();
            assert_eq!(ids, ["gpt-x"], "models_from_listing on {v}");
            assert_eq!(extract_model_ids(&v), ["gpt-x"], "extract_model_ids on {v}");
        }
        // A listing of nothing but empty strings is an empty catalog, with no
        // blank-id model in it.
        let only_blank = serde_json::json!({ "models": ["", ""] });
        assert!(models_from_listing(&only_blank, false, pid)
            .unwrap()
            .is_empty());
        assert!(extract_model_ids(&only_blank).is_empty());
    }

    #[test]
    fn listing_shapes_pure() {
        let pid = ProviderId::OpenaiCodex;
        let ids = |v: serde_json::Value, api: bool| {
            models_from_listing(&v, api, pid).map(|ms| {
                ms.into_iter()
                    .map(|m| (m.id, m.context_window))
                    .collect::<Vec<_>>()
            })
        };
        // models: strings, limits 0
        assert_eq!(
            ids(serde_json::json!({ "models": ["a", "b"] }), false).unwrap(),
            [("a".to_string(), 0), ("b".to_string(), 0)]
        );
        // bare top-level array of strings and of objects
        assert_eq!(
            ids(serde_json::json!(["a"]), false).unwrap(),
            [("a".to_string(), 0)]
        );
        assert_eq!(
            ids(
                serde_json::json!([{ "id": "o", "context_window": 1000 }]),
                false
            )
            .unwrap(),
            [("o".to_string(), 950)]
        );
        // public listing: ids only
        assert_eq!(
            ids(serde_json::json!({ "data": [{ "id": "p" }] }), true).unwrap(),
            [("p".to_string(), 0)]
        );
        // empty-but-recognized is an empty catalog; unrecognized is an error
        assert!(ids(serde_json::json!({ "models": [] }), false)
            .unwrap()
            .is_empty());
        assert!(ids(serde_json::json!({ "data": [] }), false)
            .unwrap()
            .is_empty());
        assert!(matches!(
            ids(serde_json::json!({ "weird": 1 }), false),
            Err(ProviderError::Json(_))
        ));
        assert!(matches!(
            ids(serde_json::json!("a string"), false),
            Err(ProviderError::Json(_))
        ));
        assert!(matches!(
            ids(serde_json::json!({ "models": "nope", "data": 3 }), false),
            Err(ProviderError::Json(_))
        ));
    }
}

#[cfg(test)]
mod outcome_tests {
    //! Every Responses reply shape (spec 2026-10-01 response-outcomes §4).
    use super::*;
    use crate::reply_error::{ErrorClass, ErrorOrigin};

    fn client() -> OpenAiCodexClient {
        OpenAiCodexClient::new(
            crate::auth::AuthCredentials::ApiKey { key: "k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap()
    }

    /// Feed each event in order, collecting what the stream callback saw.
    fn run(events: &[serde_json::Value]) -> (Result<LlmResponse, ProviderError>, Vec<StreamEvent>) {
        let c = client();
        let mut acc = ResponseAccumulator::new();
        let mut seen = Vec::new();
        for ev in events {
            let sse = crate::sse::SseEvent {
                event_type: "message".into(),
                data: ev.to_string(),
            };
            if let Err(e) = c.process_sse_event(&sse, &mut acc, &mut |e| seen.push(e)) {
                return (Err(e), seen);
            }
        }
        (acc.into_response(), seen)
    }

    fn created() -> serde_json::Value {
        serde_json::json!({"type": "response.created",
            "response": {"id": "resp_1", "model": "gpt-5", "status": "in_progress"}})
    }

    fn reply_of(err: ProviderError) -> Box<crate::reply_error::ApiErrorBody> {
        match err {
            ProviderError::Reply(b) => b,
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    #[test]
    fn incomplete_event_max_output_tokens() {
        let (r, seen) = run(&[
            created(),
            serde_json::json!({"type": "response.output_text.delta", "delta": "partial"}),
            serde_json::json!({"type": "response.incomplete", "response": {
                "id": "resp_1", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [],
                "usage": {"input_tokens": 12, "output_tokens": 34,
                          "input_tokens_details": {"cached_tokens": 4}}}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::MaxTokens);
        assert_eq!(r.stop.wire.value.as_deref(), Some("max_output_tokens"));
        assert_eq!(
            r.stop.wire.details.as_ref().unwrap()["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert_eq!(r.usage.input_tokens, 12);
        assert_eq!(r.usage.output_tokens, 34);
        assert_eq!(r.usage.cached_tokens, 4);
        assert!(seen
            .iter()
            .any(|e| matches!(e, StreamEvent::UsageSnapshot(u) if u.output_tokens == 34)));
    }

    #[test]
    fn incomplete_event_content_filter() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.incomplete", "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "content_filter"}}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Safety);
        assert_eq!(r.stop.wire.value.as_deref(), Some("content_filter"));
    }

    #[test]
    fn incomplete_event_other_or_missing_reason() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.incomplete", "response": {
                "incomplete_details": {"reason": "steered"}}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Incomplete);
        assert_eq!(r.stop.wire.value.as_deref(), Some("steered"));

        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.incomplete", "response": {}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Incomplete);
        assert_eq!(r.stop.wire.value.as_deref(), Some("incomplete"));
        assert!(r.stop.wire.details.is_none());
    }

    #[test]
    fn completed_with_incomplete_status_is_incomplete() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"}}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::MaxTokens);
        assert_eq!(r.stop.wire.value.as_deref(), Some("max_output_tokens"));
    }

    #[test]
    fn incomplete_with_function_call_stays_incomplete() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.incomplete", "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{"type": "function_call", "call_id": "c1", "name": "f"}]}}),
        ]);
        assert_eq!(r.unwrap().stop.reason, StopReason::MaxTokens);
    }

    #[test]
    fn completed_with_function_call_is_tool_use() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "completed",
                "output": [{"type": "function_call", "call_id": "c1", "name": "f"}]}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::ToolUse);
        assert_eq!(r.stop.wire.value.as_deref(), Some("completed"));
    }

    #[test]
    fn cancelled_status_is_incomplete() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "cancelled", "output": []}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Incomplete);
        assert_eq!(r.stop.wire.value.as_deref(), Some("cancelled"));
    }

    #[test]
    fn refusal_events_become_refusal() {
        let (r, seen) = run(&[
            created(),
            serde_json::json!({"type": "response.refusal.delta", "delta": "I cannot "}),
            serde_json::json!({"type": "response.refusal.delta", "delta": "assist."}),
            serde_json::json!({"type": "response.refusal.done", "refusal": "I cannot assist."}),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "completed", "output": []}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Refusal);
        // The provider's own wire value is kept; the refusal is the reason.
        assert_eq!(r.stop.wire.value.as_deref(), Some("completed"));
        let detail = r.stop.refusal.clone().expect("refusal detail");
        assert_eq!(detail.explanation.as_deref(), Some("I cannot assist."));
        assert_eq!(detail.source, RefusalSource::Model);
        assert!(detail.category.is_none());
        assert!(detail.recommended_model.is_none());
        assert!(
            !seen.iter().any(|e| matches!(e, StreamEvent::TextDelta(_))),
            "a refusal is not answer text"
        );
        assert!(r.text().is_none());
    }

    #[test]
    fn refusal_deltas_alone_accumulate() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.refusal.delta", "delta": "No "}),
            serde_json::json!({"type": "response.refusal.delta", "delta": "way."}),
            serde_json::json!({"type": "response.completed", "response": {"status": "completed"}}),
        ]);
        let r = r.unwrap();
        assert_eq!(
            r.stop.refusal.unwrap().explanation.as_deref(),
            Some("No way.")
        );
    }

    #[test]
    fn refusal_content_part_becomes_refusal() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "refusal",
                             "refusal": "Not able to help with that example."}]}}),
            serde_json::json!({"type": "response.completed", "response": {"status": "completed"}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Refusal);
        assert_eq!(
            r.stop.refusal.unwrap().explanation.as_deref(),
            Some("Not able to help with that example.")
        );
    }

    #[test]
    fn refusal_part_in_non_streaming_response() {
        let r = parse_response(&serde_json::json!({
            "id": "resp_2", "model": "gpt-5", "status": "completed",
            "output": [{"type": "message", "content": [
                {"type": "refusal", "refusal": "Declined."}]}]
        }))
        .unwrap();
        assert_eq!(r.stop.reason, StopReason::Refusal);
        assert_eq!(r.stop.wire.value.as_deref(), Some("completed"));
        assert!(r.text().is_none());
    }

    #[test]
    fn failed_event_is_a_classified_stream_error() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.failed", "response": {
                "status": "failed",
                "error": {"code": "server_error", "message": "boom"}}}),
        ]);
        let body = reply_of(r.unwrap_err());
        assert_eq!(body.origin, ErrorOrigin::Stream);
        assert_eq!(body.class, ErrorClass::Server);
        assert!(body.is_retryable());
        assert_eq!(body.message, "boom");
    }

    #[test]
    fn failed_event_policy_code_is_policy() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.failed", "response": {
                "status": "failed",
                "error": {"code": "bio_policy", "message": "declined by policy"}}}),
        ]);
        let body = reply_of(r.unwrap_err());
        assert_eq!(body.class, ErrorClass::Policy);
        assert!(!body.is_retryable());
    }

    #[test]
    fn error_event_is_a_stream_error() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "error", "code": "rate_limit_exceeded",
                "message": "slow down", "param": null}),
        ]);
        let body = reply_of(r.unwrap_err());
        assert_eq!(body.origin, ErrorOrigin::Stream);
        assert_eq!(body.class, ErrorClass::RateLimited);
        assert_eq!(body.message, "slow down");
    }

    fn bad_args_stream(terminal: serde_json::Value) -> Result<LlmResponse, ProviderError> {
        run(&[
            created(),
            serde_json::json!({"type": "response.output_item.added", "item": {
                "type": "function_call", "call_id": "call_9", "name": "read_file"}}),
            serde_json::json!({"type": "response.function_call_arguments.delta",
                "delta": "{\"path\": \"/tm"}),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_9", "name": "read_file",
                "arguments": "{\"path\": \"/tm"}}),
            terminal,
        ])
        .0
    }

    #[test]
    fn bad_arguments_under_max_tokens_are_truncated_tool() {
        let r = bad_args_stream(serde_json::json!({
            "type": "response.incomplete", "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"}}}))
        .unwrap();
        assert_eq!(r.stop.reason, StopReason::MaxTokens);
        let d = r.stop.wire.details.as_ref().unwrap();
        assert_eq!(d["truncated_tool"]["name"], "read_file");
        assert_eq!(d["truncated_tool"]["id"], "call_9");
        assert!(d["truncated_tool"]["error"].is_string());
        assert!(r.tool_calls().is_empty(), "the bad block is dropped");
    }

    #[test]
    fn bad_arguments_otherwise_are_malformed_tool_call() {
        let r = bad_args_stream(serde_json::json!({
            "type": "response.completed", "response": {"status": "completed"}}))
        .unwrap();
        assert_eq!(r.stop.reason, StopReason::MalformedToolCall);
        assert_eq!(
            r.stop.wire.details.as_ref().unwrap()["malformed_tool"]["name"],
            "read_file"
        );
        assert!(r.tool_calls().is_empty());
    }

    #[test]
    fn bad_arguments_in_non_streaming_response() {
        let r = parse_response(&serde_json::json!({
            "id": "resp_3", "model": "gpt-5", "status": "completed",
            "output": [{"type": "function_call", "call_id": "c", "name": "f",
                        "arguments": "{\"a\":"}]
        }))
        .unwrap();
        assert_eq!(r.stop.reason, StopReason::MalformedToolCall);
        assert!(r.stop.wire.details.as_ref().unwrap()["malformed_tool"].is_object());
    }

    fn tool_input(r: &LlmResponse) -> serde_json::Value {
        match r.tool_calls().as_slice() {
            [ContentBlock::ToolUse { id, name, input }] => {
                assert_eq!((id.as_str(), name.as_str()), ("call_0", "list_files"));
                input.clone()
            }
            other => panic!("expected one tool call, got {other:?}"),
        }
    }

    fn zero_arg_call(item_arguments: Option<&str>) -> Result<LlmResponse, ProviderError> {
        let mut item = serde_json::json!({
            "type": "function_call", "call_id": "call_0", "name": "list_files"});
        if let Some(a) = item_arguments {
            item["arguments"] = serde_json::json!(a);
        }
        run(&[
            created(),
            serde_json::json!({"type": "response.output_item.added", "item": {
                "type": "function_call", "call_id": "call_0", "name": "list_files"}}),
            serde_json::json!({"type": "response.output_item.done", "item": item}),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "completed",
                "output": [{"type": "function_call", "call_id": "call_0"}]}}),
        ])
        .0
    }

    #[test]
    fn zero_arg_call_without_deltas_uses_item_arguments() {
        let r = zero_arg_call(Some("{}")).unwrap();
        assert_eq!(r.stop.reason, StopReason::ToolUse);
        assert_eq!(tool_input(&r), serde_json::json!({}));
        // Whitespace-only arguments count as empty too.
        let r = zero_arg_call(Some("  ")).unwrap();
        assert_eq!(r.stop.reason, StopReason::ToolUse);
    }

    #[test]
    fn zero_arg_call_without_deltas_or_arguments_is_empty_object() {
        let r = zero_arg_call(None).unwrap();
        assert_eq!(r.stop.reason, StopReason::ToolUse);
        assert_eq!(tool_input(&r), serde_json::json!({}));
    }

    #[test]
    fn incomplete_event_without_response_is_incomplete() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.incomplete"}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Incomplete);
        assert_eq!(r.stop.wire.value.as_deref(), Some("incomplete"));
    }

    #[test]
    fn bare_completed_event_without_response_stays_unreported() {
        let (r, _) = run(&[created(), serde_json::json!({"type": "response.completed"})]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::Unreported);
        assert!(r.stop.wire.value.is_none());
    }

    #[test]
    fn unfinished_terminal_statuses_are_incomplete() {
        for status in ["failed", "queued", "in_progress"] {
            let (r, _) = run(&[
                created(),
                serde_json::json!({"type": "response.completed",
                    "response": {"status": status, "output": []}}),
            ]);
            let r = r.unwrap();
            assert_eq!(r.stop.reason, StopReason::Incomplete, "{status}");
            assert_eq!(r.stop.wire.value.as_deref(), Some(status));
        }
    }

    #[test]
    fn streamed_tool_use_counts_when_output_is_empty() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.output_item.added", "item": {
                "type": "function_call", "call_id": "call_5", "name": "f"}}),
            serde_json::json!({"type": "response.function_call_arguments.delta", "delta": "{}"}),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_5", "name": "f", "arguments": "{}"}}),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "completed", "output": []}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::ToolUse);
        assert_eq!(r.tool_calls().len(), 1);
    }

    #[test]
    fn streamed_tool_use_does_not_override_incomplete_or_refusal() {
        let call = |terminal: serde_json::Value| {
            run(&[
                created(),
                serde_json::json!({"type": "response.output_item.added", "item": {
                    "type": "function_call", "call_id": "call_6", "name": "f"}}),
                serde_json::json!({"type": "response.function_call_arguments.delta",
                    "delta": "{}"}),
                serde_json::json!({"type": "response.output_item.done", "item": {
                    "type": "function_call", "call_id": "call_6", "name": "f",
                    "arguments": "{}"}}),
                serde_json::json!({"type": "response.refusal.done", "refusal": "No."}),
                terminal,
            ])
            .0
            .unwrap()
        };
        let r = call(
            serde_json::json!({"type": "response.incomplete", "response": {
            "status": "incomplete", "incomplete_details": {"reason": "content_filter"},
            "output": []}}),
        );
        // Refusal is applied after the incomplete mapping.
        assert_eq!(r.stop.reason, StopReason::Refusal);
        assert_eq!(
            r.stop.wire.details.as_ref().unwrap()["incomplete_details"]["reason"],
            "content_filter"
        );

        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.output_item.added", "item": {
                "type": "function_call", "call_id": "call_7", "name": "f"}}),
            serde_json::json!({"type": "response.function_call_arguments.delta", "delta": "{}"}),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_7", "name": "f", "arguments": "{}"}}),
            serde_json::json!({"type": "response.incomplete", "response": {
                "status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
                "output": []}}),
        ]);
        assert_eq!(r.unwrap().stop.reason, StopReason::MaxTokens);
    }

    #[test]
    fn no_terminal_event_is_incomplete_stream() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.output_text.delta", "delta": "half an ans"}),
        ]);
        match r {
            Err(ProviderError::IncompleteStream(m)) => {
                assert_eq!(m, "openai-codex: no terminal response event")
            }
            other => panic!("expected IncompleteStream, got {other:?}"),
        }
    }

    #[test]
    fn empty_stream_is_unexpected_end() {
        let (r, _) = run(&[]);
        assert!(matches!(r, Err(ProviderError::UnexpectedEndOfStream)));
    }

    #[test]
    fn non_streaming_incomplete_and_failed() {
        let r = parse_response(&serde_json::json!({
            "id": "r", "model": "m", "status": "incomplete",
            "incomplete_details": {"reason": "content_filter"}, "output": []
        }))
        .unwrap();
        assert_eq!(r.stop.reason, StopReason::Safety);

        let err = parse_response(&serde_json::json!({
            "id": "r", "status": "failed",
            "error": {"code": "bio_policy", "message": "no"}
        }))
        .unwrap_err();
        assert_eq!(reply_of(err).class, ErrorClass::Policy);
    }

    /// A `function_call` whose `output_item.added` was missed is built from
    /// the done item's own `call_id`/`name`/`arguments`, not dropped.
    #[test]
    fn function_call_done_without_added_is_kept() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_0", "name": "list_files",
                "arguments": "{\"dir\":\"src\"}"}}),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "completed", "output": []}}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::ToolUse);
        assert_eq!(tool_input(&r), serde_json::json!({"dir": "src"}));

        // Streamed argument deltas still win over the item's arguments.
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.function_call_arguments.delta",
                "delta": "{\"dir\":\"lib\"}"}),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_0", "name": "list_files",
                "arguments": "{\"dir\":\"src\"}"}}),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "completed", "output": []}}),
        ]);
        assert_eq!(tool_input(&r.unwrap()), serde_json::json!({"dir": "lib"}));

        // Empty everywhere → {}.
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_0", "name": "list_files",
                "arguments": ""}}),
            serde_json::json!({"type": "response.completed", "response": {
                "status": "completed", "output": []}}),
        ]);
        assert_eq!(tool_input(&r.unwrap()), serde_json::json!({}));
    }

    /// The non-streaming parser treats empty arguments as the stream does:
    /// a zero-parameter call, `{}`.
    #[test]
    fn non_streaming_empty_arguments_are_an_empty_object() {
        for args in [Some(""), Some("  "), None] {
            let mut item = serde_json::json!({
                "type": "function_call", "call_id": "call_0", "name": "list_files"});
            if let Some(a) = args {
                item["arguments"] = serde_json::json!(a);
            }
            let r = parse_response(&serde_json::json!({
                "id": "r", "model": "m", "status": "completed", "output": [item]
            }))
            .unwrap();
            assert_eq!(r.stop.reason, StopReason::ToolUse, "{args:?}");
            assert_eq!(tool_input(&r), serde_json::json!({}), "{args:?}");
        }
    }

    /// A terminal event that reports nothing is `Unreported`, promoted to
    /// `ToolUse` when the turn called a function (the shared promotion rule).
    #[test]
    fn bare_completed_event_with_a_streamed_call_is_tool_use() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "response.output_item.added", "item": {
                "type": "function_call", "call_id": "call_0", "name": "list_files"}}),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "call_0", "name": "list_files",
                "arguments": "{}"}}),
            serde_json::json!({"type": "response.completed"}),
        ]);
        let r = r.unwrap();
        assert_eq!(r.stop.reason, StopReason::ToolUse);
        assert!(r.stop.wire.value.is_none());
    }

    /// The Responses API's flat `error` event with no code: no kind, so it
    /// is retried; with a code it classifies by the code.
    #[test]
    fn flat_error_event_without_a_code_is_retried() {
        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "error", "code": null, "message": "stream reset", "param": null}),
        ]);
        let body = reply_of(r.unwrap_err());
        assert_eq!(body.kind, None);
        assert_eq!(body.class, ErrorClass::Unrecognized);
        assert!(body.is_retryable());

        let (r, _) = run(&[
            created(),
            serde_json::json!({"type": "error", "code": "rate_limit_exceeded", "message": "slow down"}),
        ]);
        let body = reply_of(r.unwrap_err());
        assert_eq!(body.kind.as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(body.class, ErrorClass::RateLimited);
    }
}

#[cfg(test)]
mod cache_write_usage_tests {
    use super::*;
    use std::sync::Arc;

    fn client() -> OpenAiCodexClient {
        OpenAiCodexClient::new(
            crate::auth::AuthCredentials::ApiKey { key: "k".into() },
            None,
            Arc::new(rupu_netflow::NullSink),
        )
        .unwrap()
    }

    /// A gpt-5.6-sol usage object: 100,000 cache reads, 100,000 cache writes
    /// (50,000 at each lifetime), 10,000 output, `input` in total.
    fn sol_usage(input: u64) -> serde_json::Value {
        serde_json::json!({
            "input_tokens": input,
            "output_tokens": 10_000,
            "input_tokens_details": {
                "cached_tokens": 100_000,
                "cache_write_tokens": 100_000,
                "cache_write_tokens_details": {"ttl_30m_tokens": 50_000, "ttl_12h_tokens": 50_000}
            }
        })
    }

    fn streamed(usage: serde_json::Value) -> (Usage, Vec<Usage>) {
        let c = client();
        let mut acc = ResponseAccumulator::new();
        let mut snapshots = Vec::new();
        for ev in [
            serde_json::json!({"type": "response.output_text.delta", "delta": "ok"}),
            serde_json::json!({"type": "response.completed", "response": {
                "id": "resp_s", "model": "gpt-5.6-sol", "status": "completed",
                "output": [], "usage": usage}}),
        ] {
            let sse = crate::sse::SseEvent {
                event_type: "message".into(),
                data: ev.to_string(),
            };
            c.process_sse_event(&sse, &mut acc, &mut |e| {
                if let StreamEvent::UsageSnapshot(u) = e {
                    snapshots.push(u);
                }
            })
            .unwrap();
        }
        (acc.into_response().unwrap().usage, snapshots)
    }

    fn unary(usage: serde_json::Value) -> Usage {
        parse_response(&serde_json::json!({
            "id": "resp_u", "model": "gpt-5.6-sol", "status": "completed",
            "output": [{"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}]}],
            "usage": usage
        }))
        .unwrap()
        .usage
    }

    fn priced(u: &Usage) -> f64 {
        let sol = rupu_config::pricing::lookup(
            &rupu_config::PricingConfig::default(),
            "openai-codex",
            "gpt-5.6-sol",
            "any",
        )
        .unwrap();
        let c = sol.cost_usd_call(&rupu_config::CallTokens {
            input: u64::from(u.input_tokens),
            output: u64::from(u.output_tokens),
            cached: u64::from(u.cached_tokens),
            cache_write: u64::from(u.cache_write_tokens),
            cache_write_long: u64::from(u.cache_write_long_tokens),
        });
        assert!(!c.partial);
        c.usd
    }

    #[test]
    fn cache_writes_and_their_lifetime_split_are_read_on_both_paths() {
        for (input, want) in [(272_000, 1.64750), (272_001, 3.14501)] {
            let (stream, snaps) = streamed(sol_usage(input));
            let one = unary(sol_usage(input));
            for u in [&stream, &snaps[0], &one] {
                assert_eq!(u.input_tokens as u64, input);
                assert_eq!(u.cached_tokens, 100_000);
                assert_eq!(u.cache_write_tokens, 100_000);
                assert_eq!(u.cache_write_long_tokens, 50_000);
                assert!(!u.cache_write_unreported);
                let usd = priced(u);
                assert!((usd - want).abs() < 1e-9, "{input}: {usd} vs {want}");
            }
        }
    }

    #[test]
    fn a_missing_cache_write_count_is_not_a_reported_zero() {
        let missing = serde_json::json!({"input_tokens": 10, "output_tokens": 1,
            "input_tokens_details": {"cached_tokens": 0}});
        let zero = serde_json::json!({"input_tokens": 10, "output_tokens": 1,
            "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0}});
        assert!(unary(missing.clone()).cache_write_unreported);
        assert!(streamed(missing).0.cache_write_unreported);
        let u = unary(zero.clone());
        assert!(!u.cache_write_unreported);
        assert_eq!(u.cache_write_tokens, 0);
        assert!(!streamed(zero).0.cache_write_unreported);
    }
}

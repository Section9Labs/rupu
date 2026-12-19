//! The agent loop. Wires provider → tool dispatch (with permission
//! gating) → transcript writes → turn accounting → run-complete.
//!
//! This is the integration point of `rupu-providers`, `rupu-tools`,
//! and `rupu-transcript`. The CLI (Plan 2 Phase 3) calls [`run_agent`]
//! once per `rupu run` invocation.

mod tool_stop;

use crate::outcome::OutcomeClass;
use crate::recovery::Rung0;
use crate::tool_registry::ToolRegistry;
use async_trait::async_trait;
use chrono::Utc;
use rupu_coverage::{
    flatten, render_prompt_section, write_snapshot, ConcernsBlock, CoverageWriterHandle,
    FlatCatalog,
};
use rupu_providers::overflow::{context_overflow_of, output_cap_overflow_of};
use rupu_providers::provider::LlmProvider;
use rupu_providers::reply_error::ApiErrorBody;
use rupu_providers::types::{
    ContentBlock, LlmRequest, LlmResponse, Message, Role, Stop, StopReason, StreamEvent, Usage,
};
use rupu_skills::render::REATTACH_MARKER;
use rupu_tools::{
    AliasScope, AllowAlways, Decision, DenyReason, DerivedEvent, PermissionMode, PermissionPolicy,
    ResolvedGrant, RunIdentity, Service, Surface, ToolContext,
};
use rupu_transcript::{
    Event, FileEditKind, JsonlWriter, RecoveryAction, RunMode, RunStatus, Severity,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;

/// Coverage bundle built from a `concerns:` block: the flattened catalog
/// (which the `coverage.*` tools read from the tool context) and its prompt
/// section. The `CoverageWriterHandle` is stored separately so it can be
/// consumed (shutdown) at each exit point.
struct CoverageBundle {
    catalog: Arc<FlatCatalog>,
    prompt_section: String,
}

/// A run's coverage concerns: the `concerns:` block and the catalog size
/// above which its `auto` includes render in index mode
/// (`[coverage].full_mode_max_concerns`).
#[derive(Debug, Clone)]
pub struct RunConcerns {
    pub block: ConcernsBlock,
    pub full_mode_max_concerns: usize,
}

const MAX_TOOL_RESULT_BYTES: usize = 256 * 1024;

/// Maximum times a single provider call is retried on a transient error
/// (network/decode/SSE/5xx/rate-limit) before the step is failed. The run
/// itself continues or aborts per the workflow's `continue_on_error`.
const MAX_HTTP_RETRIES: u32 = 10;

/// Capped exponential backoff for transient-error retries: 250ms, 500ms,
/// 1s, 2s, 4s, then 8s for every further attempt.
fn retry_backoff(attempt: u32) -> std::time::Duration {
    let shift = attempt.saturating_sub(1).min(5);
    std::time::Duration::from_millis(250u64 * (1u64 << shift))
}

/// Whether a provider error is worth retrying. Transient failures —
/// network/transport, response-decode, SSE-parse, unexpected stream end,
/// token-refresh blips, rate limits, and 429/5xx API errors — are retried.
/// Config/auth/client errors (unknown provider, unauthorized, bad request,
/// model unavailable, …) fail fast so we don't spin on a permanent problem.
fn is_retryable_provider_error(e: &rupu_providers::ProviderError) -> bool {
    use rupu_providers::ProviderError as E;
    // Anthropic's extra-usage 429 is refused the same way on every attempt
    // (the 1M beta triggers it, not load) — the same predicate
    // `tuned::is_retryable` uses.
    if e.is_long_context_refusal() {
        return false;
    }
    match e {
        E::Reply(b) => b.is_retryable(),
        E::Http(_)
        | E::SseParse(_)
        | E::Json(_)
        | E::UnexpectedEndOfStream
        | E::IncompleteStream(_)
        | E::TokenRefreshFailed(_)
        | E::Transient(_) => true,
        E::MissingAuth { .. }
        | E::AuthConfig(_)
        | E::NotImplemented { .. }
        | E::Preflight(_)
        | E::LongContextUnavailable { .. }
        | E::FallbackUnavailable { .. }
        | E::CacheOptionsUnavailable { .. }
        | E::Other(_) => false,
        // The process is exiting: nothing started now would finish.
        E::Terminating => false,
    }
}

/// Callback invoked by `run_agent` immediately before each tool
/// dispatch (`step_id`, `tool_name`, `blocked`). The runner translates
/// this into `Event::StepWorking { note: Some(tool_name) }` so the
/// Graph view can pulse the active node; `rupu-orchestrator`'s
/// `step_factory` additionally wraps this to emit a `tool_audit`
/// transcript event (declared/granted/blocked — see the step
/// `actions:` enforcement design). `blocked == true` means the tool
/// call was denied — either narrowed out of `agent_tools` (never
/// reached the tool registry; see the `registry.get` deny site below)
/// or, on the `Ok` path, not denied at all (`false`). A denied call
/// still gets a tool-error `ToolResult` fed back to the model — it
/// does NOT fail the run. Called from the agent's tokio task — must be
/// non-blocking.
pub type OnToolCallCallback = std::sync::Arc<dyn Fn(&str, &str, bool) + Send + Sync>;
pub type OnStreamEventCallback = std::sync::Arc<dyn Fn(StreamEvent) + Send + Sync>;

/// Which kind of LLM call a [`UsageTurn`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageKind {
    /// A normal agent turn.
    Turn,
    /// The context-compaction summariser call.
    Compaction,
}

/// One billed LLM call, as reported to [`AgentRunOpts::on_usage`]. The
/// numbers are identical to the transcript's matching `Usage` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageTurn {
    pub kind: UsageKind,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    /// Billable output (output + reasoning) — identical to the transcript.
    pub output_tokens: u64,
    /// Cache reads — a subset of `input_tokens`.
    pub cached_tokens: u64,
    /// Cache writes — a subset of `input_tokens`, like `cached_tokens`.
    pub cache_write_tokens: u64,
    /// The share of `cache_write_tokens` written at the provider's long
    /// cache lifetime.
    pub cache_write_long_tokens: u64,
    /// The provider gave no cache-write count (vs. reporting `0`).
    pub cache_write_unreported: bool,
    /// The model the provider says it served, when it differs from `model`
    /// (an alias). Recorded beside `model`; pricing stays on `model`.
    pub served_model: Option<String>,
}

/// The model a reply says served it, when it differs from the requested one.
fn served_model_of(requested: &str, reply_model: &str) -> Option<String> {
    let s = reply_model.trim();
    (!s.is_empty() && s != requested).then(|| s.to_string())
}

pub type OnUsageCallback = std::sync::Arc<dyn Fn(&UsageTurn) + Send + Sync>;

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

pub(crate) fn clamp_tool_result_text(input: &str) -> String {
    if input.len() <= MAX_TOOL_RESULT_BYTES {
        return input.to_string();
    }
    let prefix = truncate_utf8_bytes(input, MAX_TOOL_RESULT_BYTES);
    format!(
        "{prefix}\n… [truncated {} bytes]",
        input.len().saturating_sub(prefix.len())
    )
}

/// Canonical seed hash: sha256 over the exact serde_json string of the
/// seeded `Vec<Message>`, hex-encoded. Replay recomputes this with the
/// same serializer to verify a seed reference chain.
pub(crate) fn seed_sha256(messages: &[Message]) -> String {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::to_string(messages).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(canonical.as_bytes());
    format!("{:x}", h.finalize())
}

/// Append a user turn without breaking role alternation. When the
/// conversation already ends in a user message (a seed that ends on the
/// prompt or on tool results), `text` joins that message as an extra block
/// instead of becoming a second consecutive user message, which some
/// providers reject. `replay::reconstruct_messages` applies the same rule,
/// so replaying a transcript keeps reproducing what the runner sent.
pub(crate) fn push_user_turn(messages: &mut Vec<Message>, text: &str) {
    match messages.last_mut() {
        Some(last) if last.role == Role::User => last.content.push(ContentBlock::Text {
            text: text.to_string(),
        }),
        _ => messages.push(Message::user(text)),
    }
}

/// Drop the oldest assistant↔user exchange from the conversation so the
/// next request fits the model's context window. Preserves Anthropic's
/// invariants: the message list still starts with the original (user)
/// message, roles stay alternating, and tool_use/tool_result pairs are
/// removed together (we remove a single adjacent [Assistant, User] pair,
/// which keeps strict alternation intact). Never touches the first message
/// (the anchor user turn) or the last message (the current turn). Returns
/// the number of messages dropped (0 if there is nothing safe to drop).
fn trim_oldest_exchange(messages: &mut Vec<Message>) -> usize {
    // Need at least: anchor user [0], one droppable exchange [1,2], and the
    // current turn [last]. So len >= 4 and indices 1,2 must not be the last.
    if messages.len() < 4 {
        return 0;
    }
    if messages[1].role == Role::Assistant && messages[2].role == Role::User {
        messages.drain(1..=2);
        return 2;
    }
    0
}

/// The input limit a run falls back to on `ProviderError::LongContextUnavailable`
/// (no extra-usage entitlement for 1M context): the standard window.
const STANDARD_CONTEXT_WINDOW: u32 = 200_000;

/// Estimate token count for a slice of messages using chars/4 approximation.
/// Kept for reference and tests; production sizing now uses calibrated char budgets.
#[allow(dead_code)]
pub(crate) fn estimate_tokens(messages: &[Message]) -> usize {
    messages
        .iter()
        .flat_map(|m| m.content.iter())
        .map(|block| match block {
            ContentBlock::Text { text } => text.len() / 4,
            ContentBlock::ToolUse { name, input, .. } => {
                let input_str = input.to_string();
                (name.len() + input_str.len()) / 4
            }
            ContentBlock::ToolResult { content, .. } => content.len() / 4,
            // raw is what goes on the wire (thinking text + signature); text is
            // only a display summary and is None when display is "omitted".
            ContentBlock::Reasoning { raw, .. } => raw.to_string().len() / 4,
            ContentBlock::Unknown { .. } | ContentBlock::Fallback { .. } => 0,
        })
        .sum()
}

/// Sum raw character counts across all content blocks in a message.
/// Used for char-budget partitioning (calibrated via the provider's real token count).
fn message_chars(m: &Message) -> usize {
    m.content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.len(),
            ContentBlock::ToolUse { name, input, .. } => {
                let input_str = input.to_string();
                name.len() + input_str.len()
            }
            ContentBlock::ToolResult { content, .. } => content.len(),
            // raw is what goes on the wire (thinking text + signature); text is
            // only a display summary and is None when display is "omitted".
            ContentBlock::Reasoning { raw, .. } => raw.to_string().len(),
            ContentBlock::Unknown { .. } | ContentBlock::Fallback { .. } => 0,
        })
        .sum()
}

/// Partition `messages` into `(middle_start, recent_start)` for compaction.
///
/// - `messages[0..middle_start]` = task (always index 0, so `middle_start = 1`)
/// - `messages[middle_start..recent_start]` = middle to summarise
/// - `messages[recent_start..]` = recent verbatim
///
/// `recent_budget_chars` is a raw character budget derived from the provider's
/// real `input_tokens` (see `compact_context`). Walking in chars avoids the
/// ~2x undercount that the old `chars/4` token estimate produced for code/JSON
/// heavy conversations, which caused compaction to treat the entire history as
/// "recent" and skip.
///
/// Returns `None` if there is nothing in the middle (i.e. `recent_start <= 1`).
pub(crate) fn partition_for_compaction(
    messages: &[Message],
    recent_budget_chars: usize,
) -> Option<(usize, usize)> {
    let middle_start = 1usize;
    if messages.len() <= 2 {
        return None;
    }

    // Walk from the end, accumulating chars, to find recent_start.
    let mut accumulated = 0usize;
    let mut recent_start = messages.len();

    // Always keep at least the last 2 messages (one complete exchange).
    let min_recent_start = messages.len().saturating_sub(2);

    for i in (middle_start..messages.len()).rev() {
        let msg_chars = message_chars(&messages[i]);
        if recent_start <= min_recent_start && accumulated + msg_chars > recent_budget_chars {
            // We already keep the minimum two, and this message would exceed
            // the budget — stop.
            break;
        }
        accumulated += msg_chars;
        recent_start = i;
    }

    // Don't split a tool_use / tool_result pair:
    // if messages[recent_start] is a User message with ToolResult content
    // AND messages[recent_start - 1] is an Assistant with ToolUse content,
    // move recent_start back by 1 to include the assistant turn.
    if recent_start > middle_start && recent_start < messages.len() {
        let is_tool_result_user = messages[recent_start].role == Role::User
            && messages[recent_start]
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        let prev_is_tool_use_assistant = messages[recent_start - 1].role == Role::Assistant
            && messages[recent_start - 1]
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
        if is_tool_result_user && prev_is_tool_use_assistant {
            recent_start -= 1;
        }
    }

    if recent_start <= middle_start {
        return None;
    }

    Some((middle_start, recent_start))
}

/// Opens the summary block of a compacted history's first message (after
/// the task text, before any re-attached skills). The task-text extraction
/// skips a block that starts with it, so the next compaction replaces the
/// summary rather than stacking a new one on it: the new summary already
/// covers the old one, which is part of what it summarised.
pub const SUMMARY_MARKER: &str = "<prior-work-summary>";

/// How a summary was attached before [`SUMMARY_MARKER`]: appended to the
/// task text in the same block. A first block that holds it is cut there.
const LEGACY_SUMMARY_HEADING: &str = "\n\n## Summary of prior work\n";

/// The summary block of a compacted first message.
fn summary_block(summary: &str) -> String {
    format!(
        "{SUMMARY_MARKER}\n## Summary of prior work\n{summary}\n</{}",
        &SUMMARY_MARKER[1..]
    )
}

/// Whether `text` is a block [`summary_block`] made: opened by
/// [`SUMMARY_MARKER`] and closed by its end tag. Recognised at any index —
/// with no task text it is the first block.
fn is_summary_block(text: &str) -> bool {
    text.starts_with(SUMMARY_MARKER)
        && text
            .strip_suffix('>')
            .and_then(|t| t.strip_suffix(&SUMMARY_MARKER[1..SUMMARY_MARKER.len() - 1]))
            .is_some_and(|t| t.ends_with("</"))
}

/// The task text of a (possibly already compacted) first message: its text
/// blocks, joined, without an earlier summary or a re-attached skills block
/// (the next re-attach puts the skills back, once; spec 2026-10-12 §6). The
/// first block is the task whatever it starts with, unless it is a summary
/// block; a legacy summary appended to it ([`LEGACY_SUMMARY_HEADING`]) is
/// cut off.
pub(crate) fn task_text_of(first: &Message) -> String {
    first
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .enumerate()
        .filter_map(|(i, text)| {
            if is_summary_block(text) {
                None
            } else if i == 0 {
                Some(match text.find(LEGACY_SUMMARY_HEADING) {
                    Some(at) => &text[..at],
                    None => text,
                })
            } else if text.starts_with(REATTACH_MARKER) {
                None
            } else {
                Some(text)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Rebuild the compacted message list from task text, a summary, and the
/// recent messages. The summary is its own block, opened by
/// [`SUMMARY_MARKER`].
pub(crate) fn rebuild_compacted(
    task_text: &str,
    summary: &str,
    recent: Vec<Message>,
) -> Vec<Message> {
    let mut content = Vec::with_capacity(2);
    if !task_text.is_empty() {
        content.push(ContentBlock::Text {
            text: task_text.to_string(),
        });
    }
    content.push(ContentBlock::Text {
        text: summary_block(summary),
    });
    let mut result = vec![Message {
        role: Role::User,
        content,
    }];
    result.extend(recent);
    result
}

/// Output cap of the compaction summariser call — and so the most the summary
/// adds to the compacted history.
const SUMMARY_MAX_TOKENS: u32 = 8192;

/// Most summariser calls one compaction makes. A history that needs more at
/// its summary input cap is not compacted (a recoverable error).
pub const MAX_SUMMARY_PASSES: usize = 8;

/// System prompt of the compaction summariser call.
const SUMMARY_SYSTEM: &str = "You condense agent conversations into notes the agent \
continues from. You write the summary only; you never continue the conversation.";

/// The user turn that ends the summariser call's history.
const SUMMARY_INSTRUCTION: &str = "The conversation above is being compacted. Do not \
continue it, answer its last message or call any tool: summarize the conversation so far \
for continuation. Preserve, as concise structured notes: the objective/task; key decisions \
and conclusions; findings and their locations; files/areas already examined; the current \
state, including any request still being worked on; and any open threads or planned next \
steps. Omit chit-chat and redundant tool output. This summary replaces the omitted turns, \
so it must be self-contained.";

/// Opens the user turn that carries the running summary into a later pass
/// of a compaction summarised in several passes.
const CHECKPOINT_PREFIX: &str = "Checkpoint of the conversation so far:\n";

/// Added to [`SUMMARY_INSTRUCTION`] in a pass that carries a checkpoint.
const CHECKPOINT_INSTRUCTION: &str = " The checkpoint above summarises the turns before \
the ones shown: fold it in, so your summary covers the checkpoint and the turns after it.";

/// Marks where a message too large for a summariser request was cut — in
/// that request only; the history itself is never edited.
pub const SUMMARY_TRUNCATION_MARKER: &str = "[… truncated for summary …]";

/// What bounds a run's compaction summariser requests besides the
/// compaction threshold. Resolved into a [`CompactionBudget`] each time
/// compaction runs, against the threshold of the model the run is on then.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactionCaps {
    /// `[compaction].summary_input_max_tokens`.
    pub summary_input_max_tokens: Option<u64>,
    /// Input size past which the model's price per token goes up (a
    /// long-context tier), when the caller knows it: a summariser request
    /// is kept under it.
    pub price_tier_boundary: Option<u64>,
}

/// How large a compaction may make its summariser requests, and what the
/// compacted history must fit under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionBudget {
    /// The input-token count compaction keeps the history under —
    /// [`ModelLimits::compact_threshold`](rupu_providers::model_limits::ModelLimits::compact_threshold).
    pub threshold: u64,
    /// Most input tokens one summariser request may carry (estimated).
    pub summary_input_cap: u64,
}

impl CompactionBudget {
    /// The budget at `threshold`: the summary input cap is the lowest of
    /// the threshold and the caps set (a zero cap is read as unset).
    pub fn new(threshold: u64, caps: CompactionCaps) -> Self {
        let summary_input_cap = [
            Some(threshold),
            caps.summary_input_max_tokens,
            caps.price_tier_boundary,
        ]
        .into_iter()
        .flatten()
        .filter(|n| *n > 0)
        .min()
        .unwrap_or(threshold);
        Self {
            threshold,
            summary_input_cap,
        }
    }
}

/// Result of compacting a conversation: the new (shorter) message list and how
/// many middle messages were replaced by the summary.
pub struct CompactionOutcome {
    pub messages: Vec<Message>,
    pub summarized_messages: usize,
    /// Token usage of each summariser call, in order (billed, but not part
    /// of the turn-scoped run totals). One entry per pass.
    pub usage: Vec<rupu_providers::Usage>,
    /// `Notice` events about how the summary was made, for the caller's
    /// transcript or log (today: `prompt_cache_options_disabled`, when the
    /// API refused the no-cache-write option and the call was retried
    /// without it).
    pub notices: Vec<Event>,
}

/// Why [`compact_messages`] did not produce a compacted history. Every
/// variant leaves the history as it was; [`Self::billed_usage`] is what the
/// caller still records.
#[derive(Debug, Error)]
pub enum CompactionError {
    /// The first summariser call failed (or was never started); nothing
    /// was billed that the caller can see.
    #[error("{0}")]
    Provider(#[from] rupu_providers::ProviderError),
    /// The summariser answered but the answer is unusable (refused,
    /// truncated or empty). The call was billed, so its usage (and that of
    /// any pass before it) comes back with the rejection.
    #[error("compaction summary rejected: {reason}")]
    Rejected {
        reason: String,
        usage: Vec<rupu_providers::Usage>,
    },
    /// A later pass of a summary made in several failed at the provider
    /// after earlier passes were billed.
    #[error("compaction summary pass {pass} failed: {source}")]
    PassFailed {
        pass: usize,
        source: rupu_providers::ProviderError,
        usage: Vec<rupu_providers::Usage>,
    },
    /// No compacted history that fits the budget could be made: the task
    /// alone is too large, the history needs more than
    /// [`MAX_SUMMARY_PASSES`] passes, or the result would not land under
    /// the threshold.
    #[error("compaction not possible: {reason}")]
    Unfit {
        reason: String,
        usage: Vec<rupu_providers::Usage>,
    },
}

impl CompactionError {
    /// The summariser calls this failed compaction was billed for.
    pub fn billed_usage(&self) -> &[rupu_providers::Usage] {
        match self {
            Self::Provider(_) => &[],
            Self::Rejected { usage, .. }
            | Self::PassFailed { usage, .. }
            | Self::Unfit { usage, .. } => usage,
        }
    }
}

/// The task message a summariser request starts with: the history's first
/// message without a re-attached skills block (skill instructions are not
/// work to summarise, and the re-attach puts them back). An earlier summary
/// stays: it is part of what is being summarised.
fn summary_task_message(first: &Message) -> Message {
    let mut text_seen = false;
    let content = first
        .content
        .iter()
        .filter(|b| match b {
            ContentBlock::Text { text } => {
                let first_text = !text_seen;
                text_seen = true;
                first_text || !text.starts_with(REATTACH_MARKER)
            }
            _ => true,
        })
        .cloned()
        .collect();
    Message {
        role: first.role.clone(),
        content,
    }
}

/// The middle `messages[start..end]` cut into the units a summary pass may
/// not split: an assistant message that calls tools stays with the user
/// message that answers them.
fn tool_pair_groups(messages: &[Message], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut i = start;
    while i < end {
        let calls_tools = messages[i].role == Role::Assistant
            && messages[i]
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
        let answered = i + 1 < end
            && messages[i + 1].role == Role::User
            && messages[i + 1]
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        let next = if calls_tools && answered {
            i + 2
        } else {
            i + 1
        };
        groups.push((i, next));
        i = next;
    }
    groups
}

/// `s` cut to about `keep` bytes (on a char boundary), marked.
fn shorten_for_summary(s: &str, keep: usize) -> String {
    if keep >= s.len() {
        return s.to_string();
    }
    let mut cut = keep;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n{SUMMARY_TRUNCATION_MARKER}", &s[..cut])
}

/// `m` shortened to about `max_chars` for a summariser request. Text, tool
/// results and tool inputs are cut proportionally, each marked with
/// [`SUMMARY_TRUNCATION_MARKER`]; reasoning blocks are kept whole (they are
/// signed). Falls back to the marker alone when even that is too large.
fn truncate_for_summary(m: &Message, max_chars: usize) -> Message {
    let total = message_chars(m);
    if total <= max_chars {
        return m.clone();
    }
    let fixed: usize = m
        .content
        .iter()
        .map(|b| match b {
            ContentBlock::Reasoning { raw, .. } => raw.to_string().len(),
            ContentBlock::ToolUse { name, .. } => name.len(),
            _ => 0,
        })
        .sum();
    let shortenable = total.saturating_sub(fixed).max(1);
    let markers = m.content.len() * (SUMMARY_TRUNCATION_MARKER.len() + 1);
    // Tool inputs re-encode as a JSON string: leave room for the escaping.
    let mut ratio = (max_chars.saturating_sub(fixed + markers) as f64 * 0.9) / shortenable as f64;
    for _ in 0..4 {
        let content: Vec<ContentBlock> = m
            .content
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text } => ContentBlock::Text {
                    text: shorten_for_summary(text, (text.len() as f64 * ratio) as usize),
                },
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => ContentBlock::ToolResult {
                    tool_use_id: tool_use_id.clone(),
                    content: shorten_for_summary(content, (content.len() as f64 * ratio) as usize),
                    is_error: *is_error,
                },
                ContentBlock::ToolUse { id, name, input } => {
                    let encoded = input.to_string();
                    let keep = (encoded.len() as f64 * ratio) as usize;
                    ContentBlock::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        input: if keep >= encoded.len() {
                            input.clone()
                        } else {
                            serde_json::json!({
                                "truncated_for_summary": shorten_for_summary(&encoded, keep)
                            })
                        },
                    }
                }
                other => other.clone(),
            })
            .collect();
        let shortened = Message {
            role: m.role.clone(),
            content,
        };
        if message_chars(&shortened) <= max_chars {
            return shortened;
        }
        ratio *= 0.5;
    }
    Message {
        role: m.role.clone(),
        content: vec![ContentBlock::Text {
            text: SUMMARY_TRUNCATION_MARKER.to_string(),
        }],
    }
}

/// Append `m` to a request's history, merging it into a trailing message
/// of the same role so roles keep alternating.
fn push_merged(messages: &mut Vec<Message>, m: Message) {
    match messages.last_mut() {
        Some(last) if last.role == m.role => last.content.extend(m.content),
        _ => messages.push(m),
    }
}

/// A compaction summariser request over `messages`.
fn summary_request(model: &str, messages: Vec<Message>) -> LlmRequest {
    LlmRequest {
        model: model.to_string(),
        system: Some(SUMMARY_SYSTEM.to_string()),
        messages,
        max_tokens: Some(SUMMARY_MAX_TOKENS),
        tools: vec![],
        cell_id: None,
        trace_id: None,
        // The history carried in this request may contain
        // `ContentBlock::Reasoning` blocks echoed back onto the wire
        // as `thinking` blocks (see `restore_reasoning_blocks` in
        // rupu-providers/src/anthropic.rs). Anthropic requires a `thinking`
        // config to be present whenever thinking blocks appear in assistant
        // history, or the request 400s. Setting `Auto` here matches the
        // thinking configuration of the surrounding turns whose history this
        // request carries, and keeps the api-key auth path consistent with
        // OAuth, which already injects adaptive thinking on requests like
        // this one (see `build_request_body` in anthropic.rs).
        thinking: Some(rupu_providers::model_tier::ThinkingLevel::Auto),
        context_window: None,
        task_type: None,
        output_format: None,
        output_schema: None,
        anthropic_task_budget: None,
        anthropic_context_management: None,
        anthropic_speed: None,
        // One-off request: its system prompt differs from the agent's and it
        // carries no tools, so its prefix matches no cached turn and no later
        // request will ever read what it would write. Caching it would only
        // pay the cache-write premium (spec 2026-09-29 §9).
        disable_prompt_cache: true,
        thinking_display: None,
        // The summariser never needs a Daybreak cyber program (and shouldn't
        // pay its premium rate); the turn requests carry it, not this one.
        openai_cyber_access: None,
    }
}

/// The estimated input tokens of a summariser request over `messages`.
fn summary_request_tokens(messages: &[Message], tokens_per_char: f64) -> u64 {
    let chars = SUMMARY_SYSTEM.len() + messages.iter().map(message_chars).sum::<usize>();
    (chars as f64 * tokens_per_char).ceil() as u64
}

/// Compact a conversation by summarising the middle messages. Returns
/// `Ok(Some(outcome))` when compaction was performed, `Ok(None)` when the
/// history is too short or there is nothing to summarise.
///
/// `budget.threshold` is the input-token count compaction keeps the history
/// under — [`ModelLimits::compact_threshold`](rupu_providers::model_limits::ModelLimits::compact_threshold),
/// the same value that triggers proactive compaction (spec 2026-09-30 §6.4,
/// headroom rule included). The compacted conversation — the task message,
/// the summary (up to [`SUMMARY_MAX_TOKENS`]) and the recent messages kept
/// verbatim — is sized to about half of it: the recent budget is half the
/// threshold NET of the task and the summary, so it lands under the
/// threshold instead of re-triggering compaction on the next turn. The last
/// two messages are always kept. A compacted history that could not land
/// under the threshold (a task too large for it) is not made: that is
/// [`CompactionError::Unfit`], found before any call when it can be.
///
/// `budget.summary_input_cap` bounds every summariser request. When the
/// task and the middle do not fit one request, the middle is summarised in
/// passes, oldest first, each carrying the task, the summary so far (as a
/// checkpoint) and the next slice of turns (never splitting a tool call
/// from its result); the last pass's summary is the summary. A single
/// message too large for a request is shortened in that request only. At
/// most [`MAX_SUMMARY_PASSES`] passes are made. Any failed pass keeps the
/// original history; every billed pass's usage comes back, on success in
/// [`CompactionOutcome::usage`], on failure in
/// [`CompactionError::billed_usage`].
///
/// `last_input_tokens` is the provider's real input token count from the most
/// recent turn. It is used to calibrate a char→token ratio so every size is
/// expressed in raw chars that correspond to the correct token count,
/// rather than relying on a fixed chars/4 estimate that undercounts
/// code/JSON-heavy conversations by ~2x.
pub async fn compact_messages(
    messages: &[Message],
    provider: &mut dyn LlmProvider,
    model: &str,
    budget: CompactionBudget,
    last_input_tokens: u32,
) -> Result<Option<CompactionOutcome>, CompactionError> {
    let mut billed = Vec::new();
    compact_messages_tracked(
        messages,
        provider,
        model,
        budget,
        last_input_tokens,
        &mut billed,
    )
    .await
}

/// [`compact_messages`], pushing each billed pass's usage onto `billed` as
/// it lands: a caller that drops the future (a pause, a cancelled turn)
/// still knows what the passes already made were billed.
pub async fn compact_messages_tracked(
    messages: &[Message],
    provider: &mut dyn LlmProvider,
    model: &str,
    budget: CompactionBudget,
    last_input_tokens: u32,
    billed: &mut Vec<rupu_providers::Usage>,
) -> Result<Option<CompactionOutcome>, CompactionError> {
    let CompactionBudget {
        threshold,
        summary_input_cap: cap,
    } = budget;
    // Calibrate: derive tokens-per-char from what the provider actually charged.
    let total_chars: usize = messages.iter().map(message_chars).sum();
    let tokens_per_char = (last_input_tokens as f64 / total_chars.max(1) as f64).max(0.25_f64);
    let tokens = |chars: usize| (chars as f64 * tokens_per_char).ceil() as u64;
    let chars_for = |tokens: u64| (tokens as f64 / tokens_per_char) as usize;

    // The task message and the summary survive outside the recent slice:
    // the budget is net of both.
    let fixed_tokens = messages.first().map_or(0, message_chars) as f64 * tokens_per_char
        + f64::from(SUMMARY_MAX_TOKENS);
    let target_recent_tokens = ((threshold / 2) as f64 - fixed_tokens).max(0.0);
    let recent_budget_chars = (target_recent_tokens / tokens_per_char) as usize;

    let (middle_start, recent_start) = match partition_for_compaction(messages, recent_budget_chars)
    {
        Some(p) => p,
        None => return Ok(None),
    };

    let task_text = task_text_of(&messages[0]);
    let recent: Vec<Message> = messages[recent_start..].to_vec();
    let recent_chars: usize = recent.iter().map(message_chars).sum();
    // Known before any call: the task and the recent messages alone do
    // not fit under the threshold, so no summary can make the history fit.
    let kept = tokens(task_text.len() + recent_chars);
    if kept >= threshold {
        return Err(CompactionError::Unfit {
            reason: format!(
                "the task and the last messages kept take ~{kept} tokens, not under the \
                 {threshold}-token threshold"
            ),
            usage: Vec::new(),
        });
    }

    // The task opens every pass; past a quarter of the cap it is shortened
    // there (only there), so the turns being summarised keep room.
    let task_msg = truncate_for_summary(&summary_task_message(&messages[0]), chars_for(cap / 4));
    let groups = tool_pair_groups(messages, middle_start, recent_start);
    let group_chars =
        |(a, b): (usize, usize)| -> usize { messages[a..b].iter().map(message_chars).sum() };

    // At least this many passes, however short the checkpoints: more than
    // allowed fails before anything is billed.
    let first_fixed = summary_request_tokens(std::slice::from_ref(&task_msg), tokens_per_char)
        + tokens(SUMMARY_INSTRUCTION.len());
    let first_room = cap.saturating_sub(first_fixed);
    let middle_tokens = tokens(groups.iter().map(|g| group_chars(*g)).sum());
    if first_room == 0 || middle_tokens.div_ceil(first_room) > MAX_SUMMARY_PASSES as u64 {
        return Err(CompactionError::Unfit {
            reason: format!(
                "summarising ~{middle_tokens} tokens of history needs more than \
                 {MAX_SUMMARY_PASSES} passes at a {cap}-token summary input cap"
            ),
            usage: Vec::new(),
        });
    }

    let mut checkpoint: Option<String> = None;
    let mut next = 0usize;
    let mut notices = Vec::new();
    let mut cache_options_refusal_noted = false;
    while next < groups.len() {
        let pass = billed.len() + 1;
        if pass > MAX_SUMMARY_PASSES {
            return Err(CompactionError::Unfit {
                reason: format!(
                    "the history needs more than {MAX_SUMMARY_PASSES} summary passes at a \
                     {cap}-token summary input cap"
                ),
                usage: billed.clone(),
            });
        }
        // The request ends with the instruction as its own user turn. Left in
        // the system prompt only, the history's last turn is what the model
        // answers: a pending user request gets acted on (a reply with no
        // text, or one like "Sure!") instead of summarised, and a trailing
        // assistant message is a prefill, which current models refuse with
        // a 400. A checkpoint is a user turn too, merged into the task's.
        let instruction = match &checkpoint {
            Some(_) => format!("{SUMMARY_INSTRUCTION}{CHECKPOINT_INSTRUCTION}"),
            None => SUMMARY_INSTRUCTION.to_string(),
        };
        let mut request = vec![task_msg.clone()];
        if let Some(cp) = &checkpoint {
            push_user_turn(&mut request, &format!("{CHECKPOINT_PREFIX}{cp}"));
        }
        let fixed = summary_request_tokens(&request, tokens_per_char) + tokens(instruction.len());
        let room = cap.saturating_sub(fixed);
        let first = next;
        let mut taken = 0usize;
        while next < groups.len() && tokens(taken + group_chars(groups[next])) <= room {
            taken += group_chars(groups[next]);
            next += 1;
        }
        if next == first {
            // The next unit alone is larger than the room left: send it
            // shortened, in this request only.
            let room_chars = chars_for(room);
            if room_chars < 4 * SUMMARY_TRUNCATION_MARKER.len() {
                return Err(CompactionError::Unfit {
                    reason: format!(
                        "a {cap}-token summary input cap leaves no room for the conversation \
                         beside the task and the summary so far"
                    ),
                    usage: billed.clone(),
                });
            }
            let (a, b) = groups[next];
            let unit_chars = group_chars(groups[next]).max(1);
            for m in &messages[a..b] {
                let share = (room_chars as f64 * message_chars(m) as f64 / unit_chars as f64)
                    .floor() as usize;
                push_merged(&mut request, truncate_for_summary(m, share));
            }
            next += 1;
        } else {
            let (a, _) = groups[first];
            let (_, b) = groups[next - 1];
            for m in &messages[a..b] {
                push_merged(&mut request, m.clone());
            }
        }
        push_user_turn(&mut request, &instruction);
        let req = summary_request(model, request);

        // The summariser is an LLM call: none once SIGTERM has arrived.
        // Checked here, in the library, so every caller is covered — the
        // agent loop (which also refuses earlier, closing its transcript as
        // aborted), `rupu session compact` and the session worker's
        // compaction turn.
        let mut sent = if rupu_providers::credential_writes::terminating() {
            Err(rupu_providers::ProviderError::Terminating)
        } else {
            provider.send(&req).await
        };
        // The API refused the option that keeps this call from writing a
        // prompt cache, and the provider has stopped sending it: note it and
        // retry once without it (the call may then pay a cache write).
        if matches!(
            sent,
            Err(rupu_providers::ProviderError::CacheOptionsUnavailable { .. })
        ) && !cache_options_refusal_noted
            && !rupu_providers::credential_writes::terminating()
        {
            cache_options_refusal_noted = true;
            notices.push(Event::Notice {
                kind: "prompt_cache_options_disabled".into(),
                message: "the API refused `prompt_cache_options` on a compaction summary call — \
                          retried without it, so summary calls may pay for a cache write"
                    .into(),
            });
            sent = provider.send(&req).await;
        }
        let resp = match sent {
            Ok(resp) => resp,
            Err(e) if billed.is_empty() => return Err(e.into()),
            Err(source) => {
                return Err(CompactionError::PassFailed {
                    pass,
                    source,
                    usage: billed.clone(),
                })
            }
        };
        billed.push(resp.usage.clone());

        // Extract summary text from the response.
        let text: String = resp
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        // A refused, truncated or empty summary must never replace the
        // history it was meant to condense: the caller treats this `Err` as
        // a failed compaction and keeps the original messages. An empty
        // reply is reported as an empty summary, the title that says what
        // was lost.
        let rejection = match crate::outcome::classify_response(&resp) {
            Some(o) if o.severity() == Severity::Error && o.class != OutcomeClass::EmptyReply => {
                Some(o.title)
            }
            _ if text.trim().is_empty() => Some("empty summary".to_string()),
            _ => None,
        };
        if let Some(title) = rejection {
            let reason = if pass > 1 {
                format!("{title} (summary pass {pass})")
            } else {
                title
            };
            return Err(CompactionError::Rejected {
                reason,
                usage: billed.clone(),
            });
        }
        checkpoint = Some(text);
    }
    let Some(summary) = checkpoint else {
        return Ok(None);
    };

    let rebuilt = rebuild_compacted(&task_text, &summary, recent);
    // The summary is at most SUMMARY_MAX_TOKENS (a longer one is truncated,
    // so rejected); the estimate never charges it more.
    let summary_tokens = tokens(summary.len()).min(u64::from(SUMMARY_MAX_TOKENS));
    let rebuilt_tokens = tokens(task_text.len() + recent_chars) + summary_tokens;
    if rebuilt_tokens >= threshold {
        return Err(CompactionError::Unfit {
            reason: format!(
                "the compacted history would take ~{rebuilt_tokens} tokens, not under the \
                 {threshold}-token threshold"
            ),
            usage: billed.clone(),
        });
    }

    Ok(Some(CompactionOutcome {
        messages: rebuilt,
        summarized_messages: recent_start - middle_start,
        usage: billed.clone(),
        notices,
    }))
}

/// Run one compaction cycle on `messages`. Returns `true` if compaction
/// was performed (messages mutated), `false` if it was skipped (no mutation).
///
/// `last_input_tokens` is the provider's real input token count from the
/// triggering turn. It is used to calibrate a char→token ratio so that the
/// recent-message budget is expressed in raw chars that correspond to the
/// correct token count, rather than relying on a fixed chars/4 estimate that
/// undercounts code/JSON-heavy conversations by ~2x.
async fn compact_context(
    messages: &mut Vec<Message>,
    opts: &mut Run,
    run_id: &str,
    seq: u32,
    writer: &mut JsonlWriter,
    last_input_tokens: u32,
) -> bool {
    // A summarizer only produces a proposed replacement. Dropping its
    // request is safe: history is committed only after a complete response.
    let cancel = opts.tool_context.services.active_run_cancel.clone();
    if is_paused(&cancel) {
        return false;
    }
    // The same threshold that triggers proactive compaction (headroom rule
    // included); `None` = input limit unknown, so nothing to size against.
    let Some(threshold) = opts.limits.compact_threshold() else {
        return false;
    };

    // Best-effort dump of the full pre-compaction messages as JSON before
    // calling compact_messages (which may mutate state via the provider).
    let backup_display = if let Some(parent) = opts.transcript_path.parent() {
        let compaction_dir = parent.join("compaction");
        let backup_filename = format!("{run_id}-{seq}.json");
        let backup_path = compaction_dir.join(&backup_filename);
        if let Err(e) = std::fs::create_dir_all(&compaction_dir) {
            tracing::warn!(error = %e, "failed to create compaction dir");
        }
        match serde_json::to_string_pretty(messages) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&backup_path, &json) {
                    tracing::warn!(error = %e, path = %backup_path.display(), "failed to write compaction backup");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to serialize messages for backup");
            }
        }
        backup_path.display().to_string()
    } else {
        "(no backup path)".to_string()
    };

    let budget = CompactionBudget::new(threshold, opts.recovery.compaction);
    let mut billed = Vec::new();
    let proposed = tokio::select! {
        biased;
        _ = wait_pause(&cancel) => None,
        // Boxed: the pass loop's state would otherwise sit inline in every
        // agent-loop future (deep enough to overflow a 2 MiB test thread).
        result = Box::pin(compact_messages_tracked(messages, opts.provider.as_mut(), &opts.model,
            budget, last_input_tokens, &mut billed)) => Some(result),
    };
    // Every billed pass is recorded once, whatever became of the compaction
    // (a pause drops the passes still to come, not the spend of those made).
    for usage in &billed {
        record_compaction_usage(opts, writer, usage);
    }
    let Some(proposed) = proposed else {
        return false;
    };
    match proposed {
        Ok(Some(outcome)) => {
            let middle_len = outcome.summarized_messages;
            *messages = outcome.messages;
            let reattached = reattach_skills(messages, opts).await;
            let post = serde_json::to_value(&*messages).unwrap_or_else(|e| {
                tracing::warn!(error = %e, "failed to serialize post-compaction messages");
                serde_json::Value::Null
            });
            if let Err(e) = writer
                .write(&Event::Compaction {
                    seq,
                    summarized_messages: middle_len as u32,
                    backup_path: backup_display.clone(),
                    messages: post,
                })
                .and_then(|_| writer.flush())
            {
                tracing::warn!(error = %e, "failed to write compaction event to transcript");
            }
            for event in &reattached {
                if let Err(e) = writer.write(event) {
                    tracing::warn!(error = %e, "failed to write a skill re-attach event");
                }
            }
            for event in &outcome.notices {
                if let Err(e) = writer.write(event) {
                    tracing::warn!(error = %e, "failed to write a compaction notice");
                }
            }
            tracing::info!(
                middle_len,
                remaining = messages.len(),
                backup = %backup_display,
                "context compacted"
            );
            true
        }
        Ok(None) => false,
        // A rejected or unfit summary was billed like any other call (its
        // usage was recorded above) even though its answer was thrown away.
        Err(CompactionError::Rejected { reason, .. }) => {
            tracing::warn!(
                reason = %reason,
                "compaction summary rejected — skipping compaction"
            );
            false
        }
        Err(e @ CompactionError::Unfit { .. }) => {
            tracing::warn!(error = %e, "compaction skipped — keeping the history");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, "compaction summariser call failed — skipping compaction");
            false
        }
    }
}

/// Spec 2026-10-12 §6: put the run's loaded skills back into the rebuilt
/// first message after compaction summarised them away
/// ([`crate::reattach_block`]), capped at a quarter of the input limit (in
/// characters, at ~4 per token: the token count itself; 32 KiB when the
/// limit is unknown). Returns the events that record it
/// ([`crate::Reattach::events`]), for after the `Compaction` event.
async fn reattach_skills(messages: &mut [Message], run: &mut Run) -> Vec<Event> {
    let Some(skills) = run.tool_context.services.skills.clone() else {
        return Vec::new();
    };
    if messages.is_empty() {
        return Vec::new();
    }
    let cap = run.limits.input.tokens.map_or(32 * 1024, |t| t as usize);
    let loaded = run.loaded_skills.clone();
    let Some(reattach) =
        tokio::task::spawn_blocking(move || crate::reattach_block(&loaded, &skills, cap))
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    else {
        return Vec::new();
    };
    let events = reattach.events();
    messages[0].content.push(ContentBlock::Text {
        text: reattach.block,
    });
    run.loaded_skills = reattach.loaded;
    events
}

/// Record a compaction summariser call's usage. The call is billed like any
/// other: write it to the transcript (tagged `purpose: compaction`) and tell
/// the usage hook, so the run's spend is complete. Deliberately NOT added to
/// `total_in`/`total_out` — those feed `RunComplete.total_tokens` and the
/// context-budget arithmetic, which are turn-scoped.
fn record_compaction_usage(opts: &Run, writer: &mut JsonlWriter, cu: &rupu_providers::Usage) {
    let billable = cu.output_tokens as u64 + cu.reasoning_tokens as u64;
    if let Err(e) = writer.write(&Event::Usage {
        provider: opts.provider_name.clone(),
        model: opts.model.clone(),
        served_model: None,
        input_tokens: cu.input_tokens,
        output_tokens: billable as u32,
        cached_tokens: cu.cached_tokens,
        cache_write_tokens: cu.cache_write_tokens,
        cache_write_long_tokens: cu.cache_write_long_tokens,
        cache_write_unreported: cu.cache_write_unreported,
        purpose: Some("compaction".to_string()),
    }) {
        tracing::warn!(error = %e, "failed to write compaction usage event to transcript");
    }
    if let Some(cb) = &opts.hooks.on_usage {
        cb(&UsageTurn {
            kind: UsageKind::Compaction,
            provider: opts.provider_name.clone(),
            model: opts.model.clone(),
            input_tokens: cu.input_tokens as u64,
            output_tokens: billable,
            cached_tokens: cu.cached_tokens as u64,
            cache_write_tokens: cu.cache_write_tokens as u64,
            cache_write_long_tokens: cu.cache_write_long_tokens as u64,
            cache_write_unreported: cu.cache_write_unreported,
            served_model: None,
        });
    }
}

/// Errors that can occur during an agent run.
#[derive(Debug, Error)]
pub enum RunError {
    #[error("provider: {0}")]
    Provider(String),
    /// A `ProviderError::Preflight` — the failure happened before any
    /// provider request was attempted (e.g. the step's agent file failed to
    /// load), so the message passes through verbatim with no `provider:`
    /// attribution.
    #[error("{0}")]
    Preflight(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("transcript: {0}")]
    Transcript(#[from] rupu_transcript::WriteError),
    #[error("context overflow at turn {turn}")]
    ContextOverflow { turn: u32 },
    #[error("max turns ({max}) reached")]
    MaxTurns { max: u32 },
    #[error("non-tty + ask mode aborted before first prompt")]
    NonTtyAskAbort,
    #[error("operator stopped run at turn {turn}")]
    OperatorStop { turn: u32 },
    /// SIGTERM has arrived (`rupu_providers::credential_writes::terminating`)
    /// and the loop refused to start another LLM call or tool dispatch: the
    /// process is exiting as soon as its pending credential writes are
    /// drained, and nothing started now would finish.
    #[error("run aborted: the process is terminating (SIGTERM)")]
    Terminating,
    #[error("coverage setup: {0}")]
    Coverage(String),
    /// The agent's `tools:` or the step's `actions:` can't be resolved
    /// (an unknown name), or a granted tool has no implementation in this
    /// run (a bug: the grant and the runner disagree).
    #[error("tool grant: {0}")]
    ToolGrant(String),
    #[error("tool approval: {0}")]
    Approval(String),
    /// The agent loop returned `Ok` — no transport/provider failure — but the
    /// run's own terminal [`RunStatus`] was not `Ok`: a `max_turns` bust, or
    /// a response outcome the recovery ladder could not fix (both
    /// `RunStatus::Error`; the latter carries `outcome`). A non-pause
    /// `RunStatus::Aborted` would land here too. Produced by
    /// [`RunResult::terminal_error`], never returned by [`run_agent`] itself.
    #[error("agent run ended in status {status:?} ({detail})")]
    TerminalStatus {
        status: RunStatus,
        detail: String,
        /// The typed cause when the run failed on a response outcome the
        /// recovery ladder could not fix (spec 2026-10-01 §5).
        outcome: Option<Box<rupu_transcript::OutcomeRecord>>,
    },
    /// The run failed on an outcome — a provider error the recovery ladder
    /// could not route around. `message` is the error text the run recorded.
    #[error("{message}")]
    Outcome {
        message: String,
        outcome: Box<rupu_transcript::OutcomeRecord>,
        /// The rung-3 hint written to the transcript's `Recovery` reason:
        /// what the operator can do next. Not part of the Display (callers
        /// match on the error text); a caller that shows the error to an
        /// operator appends it ([`RunError::hint`]).
        hint: Option<String>,
    },
}

impl RunError {
    /// The typed outcome behind this failure, when it has one.
    pub fn outcome(&self) -> Option<&rupu_transcript::OutcomeRecord> {
        match self {
            RunError::Outcome { outcome, .. } => Some(outcome),
            RunError::TerminalStatus {
                outcome: Some(outcome),
                ..
            } => Some(outcome),
            _ => None,
        }
    }

    /// The typed cause a record of this failure carries: the signal stop
    /// for a run ended by SIGTERM, or any failure while its process is
    /// being stopped by a signal (SIGTERM or SIGINT), else its outcome.
    pub fn cause(&self) -> Option<rupu_transcript::OutcomeRecord> {
        match self {
            RunError::Terminating => Some(rupu_transcript::StopCause::StoppedBySignal.record()),
            _ if rupu_providers::credential_writes::stopped_by_signal() => {
                Some(rupu_transcript::StopCause::StoppedBySignal.record())
            }
            other => other.outcome().cloned(),
        }
    }

    /// The rung-3 hint behind this failure, when the ladder ran out on it.
    pub fn hint(&self) -> Option<&str> {
        match self {
            RunError::Outcome { hint, .. } => hint.as_deref(),
            _ => None,
        }
    }
}

/// A run that could not start (W3 §3.6): its agent file did not load, its
/// provider is not declared, or its provider did not build. Who it would
/// have been and what it was asked — everything [`record_unstarted_run`]
/// writes.
pub struct UnstartedRun<'a> {
    pub transcript_path: &'a std::path::Path,
    pub run_id: &'a str,
    pub workspace_id: &'a str,
    pub agent: &'a str,
    /// The provider and model it resolved to (`unresolved` / `-` when its
    /// agent did not load).
    pub provider: &'a str,
    pub model: &'a str,
    pub mode: PermissionMode,
    pub codename: Option<&'a str>,
    pub customer: Option<&'a str>,
    /// The agent's system prompt; `None` when the agent did not load.
    pub system_prompt: Option<&'a str>,
    pub prompt: &'a UserTurn,
    /// The launch's own skill entries, as written (`RunStart.launch_skills`).
    pub launch_skills: &'a [String],
    pub launch_preload_skills: &'a [String],
    /// The run's own `rupu run` arguments (`RunStart.launch_args`), so a
    /// `--continue` of it restores them; empty for the sites that have no
    /// command of their own (workflow steps, sessions).
    pub launch_args: &'a [String],
}

/// Record a run that never started — no provider was built, so nothing was
/// asked of one — as the run that failed on its first call, and return its
/// error. The transcript reads like a run whose first provider call failed:
/// `RunStart`, the `model_limits` notice, the seed and user turn it was given,
/// `TurnStart`, then `failure`:
///
/// - `ProviderError::Preflight` (the agent did not load, or names an
///   undeclared provider) closes the run with the message verbatim and no
///   outcome → [`RunError::Preflight`];
/// - any other error (the provider did not build) is an `Outcome` the run
///   fails on, with the same `provider: …` text a failed call carries →
///   [`RunError::Outcome`].
///
/// Unlike a run that started, it offers no tools (no `tool_grant`) and climbs
/// no recovery ladder (no `Recovery` with a "add fallbacks" hint): nothing
/// was built to fall back from.
pub fn record_unstarted_run(
    run: UnstartedRun<'_>,
    failure: rupu_providers::ProviderError,
) -> RunError {
    let written = (|| -> Result<RunError, RunError> {
        JsonlWriter::create(run.transcript_path)?;
        let mut writer = JsonlWriter::append(run.transcript_path)?;
        let system_prompt = run.system_prompt.map(|p| {
            let mut p = p.to_string();
            if let Some(line) = run.codename.and_then(call_sign_line) {
                p.push_str(&line);
            }
            p
        });
        writer.write(&Event::RunStart {
            run_id: run.run_id.to_string(),
            workspace_id: run.workspace_id.to_string(),
            agent: run.agent.to_string(),
            provider: run.provider.to_string(),
            model: run.model.to_string(),
            started_at: Utc::now(),
            mode: run_mode(run.mode),
            schema: Some(2),
            system_prompt,
            codename: run.codename.map(str::to_string),
            customer: Some(run.customer.map(str::to_string)),
            launch_skills: run.launch_skills.to_vec(),
            launch_preload_skills: run.launch_preload_skills.to_vec(),
            launch_args: run.launch_args.to_vec(),
        })?;
        writer.write(&Event::Notice {
            kind: "model_limits".into(),
            message: rupu_providers::model_limits::ModelLimits::unknown()
                .describe(run.provider, Utc::now()),
        })?;
        if !run.prompt.initial_messages.is_empty() {
            writer.write(&Event::Seed {
                message_count: run.prompt.initial_messages.len() as u32,
                sha256: seed_sha256(&run.prompt.initial_messages),
                source_transcript: run
                    .prompt
                    .seed_source
                    .as_ref()
                    .map(|p| p.display().to_string()),
                messages: match run.prompt.seed_source {
                    Some(_) => None,
                    None => Some(
                        serde_json::to_value(&run.prompt.initial_messages)
                            .unwrap_or(serde_json::Value::Null),
                    ),
                },
            })?;
        }
        for content in run.prompt.user_messages() {
            writer.write(&Event::UserMessage {
                content: content.to_string(),
            })?;
        }
        if let Some(notes) = &run.prompt.project_notes {
            notes
                .validate_for(run.run_id, run.workspace_id)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            writer.write(
                &notes
                    .event()
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            )?;
        }
        let turn_idx = run.prompt.turn_index_offset;
        writer.write(&Event::TurnStart { turn_idx })?;
        let e_str = failure.to_string();
        let err = match failure {
            rupu_providers::ProviderError::Preflight(_) => {
                writer.write(&Event::RunComplete {
                    run_id: run.run_id.to_string(),
                    status: RunStatus::Error,
                    total_tokens: 0,
                    duration_ms: 0,
                    error: Some(e_str.clone()),
                    outcome: None,
                })?;
                RunError::Preflight(e_str)
            }
            other => {
                let mut o = crate::outcome::classify_error(&other);
                o.id = crate::recovery::RecoveryState::with_origin(run.provider, run.model)
                    .next_outcome_id();
                writer.write(&Event::Outcome {
                    turn_idx,
                    outcome: o.record(),
                })?;
                writer.write(&Event::RunComplete {
                    run_id: run.run_id.to_string(),
                    status: RunStatus::Error,
                    total_tokens: 0,
                    duration_ms: 0,
                    error: Some(format!("provider: {e_str}")),
                    outcome: Some(o.record()),
                })?;
                RunError::Outcome {
                    message: RunError::Provider(e_str).to_string(),
                    outcome: Box::new(o.record()),
                    hint: None,
                }
            }
        };
        writer.flush()?;
        Ok(err)
    })();
    written.unwrap_or_else(|e| e)
}

/// The run's exit once SIGTERM has arrived: close the transcript as
/// `Aborted` (saying why, with the stop as its typed cause) and hand back
/// [`RunError::Terminating`] — or the transcript error, if even that could
/// not be written.
fn terminated(
    writer: &mut JsonlWriter,
    run_id: &str,
    total_tokens: u64,
    started: Instant,
) -> RunError {
    let closed = writer
        .write(&Event::RunComplete {
            run_id: run_id.to_string(),
            status: RunStatus::Aborted,
            total_tokens,
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some("terminating (SIGTERM)".into()),
            outcome: Some(rupu_transcript::StopCause::StoppedBySignal.record()),
        })
        .and_then(|_| writer.flush());
    match closed {
        Ok(()) => RunError::Terminating,
        Err(e) => RunError::Transcript(e),
    }
}

/// The reply's content as it joins the conversation: every block but the
/// abandoned ones, in order. Replay rebuilds exactly this from the events
/// [`emit_turn_content`] writes.
fn conversation_content(content: &[ContentBlock]) -> Vec<ContentBlock> {
    let boundary = crate::outcome::fallback_boundary(content);
    content
        .iter()
        .enumerate()
        .filter(|(i, b)| !crate::outcome::is_abandoned(boundary, *i, b))
        .map(|(_, b)| b.clone())
        .collect()
}

/// An `AssistantBlock` transcript event carrying `block`'s own
/// `ContentBlock` JSON (spec 2026-10-01 §7.1).
fn assistant_block_event(block: &ContentBlock, abandoned: bool) -> Event {
    Event::AssistantBlock {
        // Infallible: every `ContentBlock` field is a string, bool or JSON
        // value.
        block: serde_json::to_value(block).unwrap_or_default(),
        abandoned,
    }
}

/// Write a turn's content blocks to the transcript in the provider's own
/// order — thinking, text, tool_use, and the blocks with no event of their
/// own (`fallback`, `unknown`) as `AssistantBlock` — exactly as the model
/// produced them (spec §3 emission-order contract; Anthropic requires a
/// `fallback` echoed where it appeared), and return the tool calls to
/// dispatch, as `(call_id, tool, input)`.
///
/// A `tool_use` or reasoning block before the reply's last `fallback` is
/// abandoned ([`crate::outcome::is_abandoned`]): it is written as `AssistantBlock {
/// abandoned: true }` so the reply is shown whole, and is neither returned
/// for dispatch nor (see [`conversation_content`]) kept in the conversation.
fn emit_turn_content(
    writer: &mut JsonlWriter,
    content: &[ContentBlock],
) -> Result<Vec<(String, String, serde_json::Value)>, RunError> {
    let mut tool_uses = Vec::new();
    let boundary = crate::outcome::fallback_boundary(content);
    for (i, block) in content.iter().enumerate() {
        if crate::outcome::is_abandoned(boundary, i, block) {
            writer.write(&assistant_block_event(block, true))?;
            continue;
        }
        match block {
            ContentBlock::Text { text } => {
                writer.write(&Event::AssistantMessage {
                    content: text.clone(),
                    thinking: None,
                })?;
            }
            ContentBlock::Reasoning {
                text,
                provider,
                model,
                raw,
            } => {
                writer.write(&Event::Thinking {
                    text: text.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    raw: raw.clone(),
                })?;
            }
            ContentBlock::ToolUse { id, name, input } => {
                writer.write(&Event::ToolCall {
                    call_id: id.clone(),
                    tool: name.clone(),
                    input: input.clone(),
                })?;
                tool_uses.push((id.clone(), name.clone(), input.clone()));
            }
            ContentBlock::ToolResult { .. } => {}
            ContentBlock::Unknown { .. } | ContentBlock::Fallback { .. } => {
                writer.write(&assistant_block_event(block, false))?;
            }
        }
    }
    Ok(tool_uses)
}

/// A discarded turn's (refused, blocked or retried) content, so the reply
/// is still shown whole: its non-text blocks — tool calls, reasoning,
/// `fallback`, `unknown` — as `AssistantBlock`s, and, when `text_unstreamed`
/// (a `no_stream` run, which wrote no `AssistantDelta`s while the reply
/// arrived), its text as `AssistantDelta`s — the event the streaming path
/// writes, so every viewer shows it the same way. Nothing here is
/// dispatched, and replay drops it all with the rest of the discarded turn.
/// A block before the reply's last `fallback` is marked abandoned, as
/// [`emit_turn_content`] marks it.
fn emit_discarded_blocks(
    writer: &mut JsonlWriter,
    content: &[ContentBlock],
    text_unstreamed: bool,
) -> Result<(), RunError> {
    let boundary = crate::outcome::fallback_boundary(content);
    for (i, block) in content.iter().enumerate() {
        match block {
            ContentBlock::Text { text } => {
                if text_unstreamed && !text.is_empty() {
                    writer.write(&Event::AssistantDelta {
                        content: text.clone(),
                    })?;
                }
            }
            ContentBlock::ToolResult { .. } => {}
            _ => {
                let abandoned = crate::outcome::is_abandoned(boundary, i, block);
                writer.write(&assistant_block_event(block, abandoned))?;
            }
        }
    }
    Ok(())
}

/// A turn's `TurnEnd`: token counts, the provider's stop (as a transcript
/// `StopRecord`) and whether the turn's content was dropped from the
/// conversation (spec 2026-10-01 §5.4).
fn turn_end_event(turn_idx: u32, resp: &LlmResponse, tokens_out: u64, discarded: bool) -> Event {
    Event::TurnEnd {
        turn_idx,
        tokens_in: Some(resp.usage.input_tokens as u64),
        tokens_out: Some(tokens_out),
        stop_reason: Some(resp.stop.wire_value_or_reason()),
        response_id: {
            let id = resp.id.trim();
            if id.is_empty() {
                None
            } else {
                Some(id.to_string())
            }
        },
        discarded,
        stop: serde_json::to_value(&resp.stop)
            .ok()
            .and_then(|v| serde_json::from_value(v).ok()),
    }
}

/// One `Event::Recovery`, built field by field (spec 2026-10-01 §7.1).
#[derive(Default)]
struct RecoveryEvent<'a> {
    outcome_id: &'a str,
    rung: u8,
    attempt: Option<u32>,
    budget: Option<u32>,
    provider: Option<String>,
    model: Option<String>,
    reason: Option<String>,
    merge_into_previous: bool,
    continues_output: bool,
}

impl RecoveryEvent<'_> {
    fn write(
        self,
        writer: &mut JsonlWriter,
        action: rupu_transcript::RecoveryAction,
    ) -> Result<(), RunError> {
        writer.write(&Event::Recovery {
            outcome_id: self.outcome_id.to_string(),
            rung: self.rung,
            action,
            attempt: self.attempt,
            budget: self.budget,
            provider: self.provider,
            model: self.model,
            reason: self.reason,
            merge_into_previous: self.merge_into_previous,
            continues_output: self.continues_output,
        })?;
        Ok(())
    }
}

/// What rung 0 may do about one outcome.
enum Rung0Step {
    /// Act: this is attempt `n` of the policy's per-turn budget.
    Act(u32),
    /// The per-turn budget is spent: climb the ladder.
    OverBudget,
    /// `MAX_RECOVERY_ACTIONS` is reached: straight to rung 3.
    Capped,
}

/// Charge one rung-0 action against the logical turn's budget (`chain` is
/// the turn the continuation chain started on) and the run's action cap.
fn rung0_step(
    recovery: &mut crate::recovery::RecoveryState,
    chain: u32,
    p: &crate::recovery::Policy,
) -> Rung0Step {
    match recovery.try_budget(chain, p.rung0, p.budget) {
        None => Rung0Step::OverBudget,
        Some(attempt) if recovery.take_action() => Rung0Step::Act(attempt),
        Some(_) => Rung0Step::Capped,
    }
}

/// What a session turn's rung-3 hint says: the operator's next `session
/// send` is the answer to rung 3 (spec 2026-10-01 §7.3).
pub const SESSION_NO_RECOVERY_HINT: &str =
    "no recovery left — send another message to continue, or start a new session on another model";

/// The rung-3 hint: what the operator can do once nothing is left to try.
/// A standalone run names both ways on: a prompt, which continues it on the
/// same model, or another model.
fn no_recovery_hint(opts: &Run) -> String {
    if opts.session_turn() {
        SESSION_NO_RECOVERY_HINT.to_string()
    } else if opts.step().is_empty() {
        let (agent, run_id) = (&opts.id.agent, &opts.id.run_id);
        format!(
            "no recovery left — continue with a prompt on the same model: rupu run {agent} --continue {run_id} \"<instruction>\", or with another model: rupu run {agent} --continue {run_id} --model <model> [--provider <provider>]"
        )
    } else {
        "no recovery left — add fallbacks: to the agent or [recovery].fallbacks to try other models"
            .to_string()
    }
}

/// The ladder ran out for a response outcome. This plan's rung 3 fails the
/// run with the hint (plan deviation 1); rungs 1–2 go in front of it.
///
/// The failing turn counts: `turn_idx` moves past it, so `RunResult.turns`
/// includes it and a session's next `turn_index_offset` never reuses its
/// index.
fn exhausted(
    writer: &mut JsonlWriter,
    opts: &Run,
    outcome: &crate::outcome::Outcome,
    turn_idx: &mut u32,
) -> Result<LoopOutcome, RunError> {
    *turn_idx += 1;
    let hint = no_recovery_hint(opts);
    RecoveryEvent {
        outcome_id: &outcome.id,
        rung: 3,
        reason: Some(hint.clone()),
        ..Default::default()
    }
    .write(writer, rupu_transcript::RecoveryAction::Failed)?;
    writer.flush()?;
    Ok(LoopOutcome::Status(
        RunStatus::Error,
        Some(format!("{}; {hint}", outcome.title)),
        Some(outcome.record()),
    ))
}

/// A reply still paused after every pause continuation is incomplete
/// (spec 2026-10-01 §5.2): a fresh `Incomplete` outcome carrying the pause
/// outcome's detail and wire.
fn still_paused(
    recovery: &mut crate::recovery::RecoveryState,
    pause: &crate::outcome::Outcome,
    budget: u32,
) -> crate::outcome::Outcome {
    crate::outcome::Outcome {
        id: recovery.next_outcome_id(),
        class: OutcomeClass::Incomplete,
        title: format!("incomplete reply · still paused after {budget} continuations"),
        detail: pause.detail.clone(),
        wire: pause.wire.clone(),
        truncated_tool: false,
    }
}

/// The ladder ran out for a provider error: write rung 3, then close the
/// run with the same `RunComplete` error text as before the ladder existed,
/// now carrying the outcome. `error` is that closing text; `message` is the
/// returned error's text.
fn provider_exhausted(
    writer: &mut JsonlWriter,
    opts: &Run,
    outcome: &crate::outcome::Outcome,
    error: String,
    message: String,
    total_tokens: u64,
    started: Instant,
) -> RunError {
    let hint = no_recovery_hint(opts);
    let closed = RecoveryEvent {
        outcome_id: &outcome.id,
        rung: 3,
        reason: Some(hint.clone()),
        ..Default::default()
    }
    .write(writer, RecoveryAction::Failed)
    .and_then(|_| {
        writer.write(&Event::RunComplete {
            run_id: opts.id.run_id.clone(),
            status: RunStatus::Error,
            total_tokens,
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(error),
            outcome: Some(outcome.record()),
        })?;
        writer.flush()?;
        Ok(())
    });
    match closed {
        Ok(()) => RunError::Outcome {
            message,
            outcome: Box::new(outcome.record()),
            hint: Some(hint),
        },
        Err(e) => e,
    }
}

/// The origin model's model-specific Anthropic request pins
/// (`contextWindow`, `anthropicSpeed`, `anthropicTaskBudget`,
/// `anthropicContextManagement`). They describe that model: a hop to a
/// different model sends none of them (a 1M beta, `speed: fast`, a task
/// budget or a context-management strategy the hop's model may not
/// support), and a hop that keeps the origin's model string keeps them all —
/// the rule `rupu run --model` applies to an agent's pins. `effort` is
/// provider-generic and is not a pin.
struct OriginPins {
    model: String,
    context_window: Option<rupu_providers::model_tier::ContextWindow>,
    anthropic_speed: Option<rupu_providers::types::Speed>,
    anthropic_task_budget: Option<u32>,
    anthropic_context_management: Option<rupu_providers::types::ContextManagement>,
    openai_cyber: Option<rupu_providers::types::CyberAccessProgram>,
}

impl OriginPins {
    fn of(opts: &Run) -> Self {
        Self {
            model: opts.model.clone(),
            context_window: opts.pins.context_window,
            anthropic_speed: opts.pins.anthropic_speed,
            anthropic_task_budget: opts.pins.anthropic_task_budget,
            anthropic_context_management: opts.pins.anthropic_context_management,
            openai_cyber: opts.pins.openai_cyber,
        }
    }

    /// Set the pins for the model `opts` now runs on.
    fn apply_to(&self, opts: &mut Run) {
        let same = opts.model == self.model;
        opts.pins.context_window = self.context_window.filter(|_| same);
        opts.pins.anthropic_speed = self.anthropic_speed.filter(|_| same);
        opts.pins.anthropic_task_budget = self.anthropic_task_budget.filter(|_| same);
        opts.pins.anthropic_context_management = self.anthropic_context_management.filter(|_| same);
        opts.pins.openai_cyber = self.openai_cyber.filter(|_| same);
    }
}

/// What rungs 1 and 2 did.
enum FallBack {
    /// Nothing left to try, or the action cap is reached: rung 3.
    Exhausted,
    /// SIGTERM has arrived: no hop was selected, built or announced. The
    /// caller closes the run with [`terminated`].
    Terminated,
    /// A hop now serves the attempt. `messages_changed`: it compacted the
    /// history or added the retry note, so a request built before the hop
    /// is stale.
    Hopped { messages_changed: bool },
}

/// Rungs 1 and 2 (spec 2026-10-01 §5.2, §6.2): move the attempt onto the
/// next fallback in the chain that builds — same-provider entries when
/// `p.rung1`, then other providers when `p.rung2`.
///
/// - Unnamed entries resolve to the provider the attempt started on
///   (`RecoveryState::with_origin`), wherever it has hopped since.
/// - Every candidate costs one recovery action, a skipped one included;
///   at `MAX_RECOVERY_ACTIONS` the ladder stops without selecting another.
/// - Once SIGTERM has arrived no hop is selected, built or announced:
///   [`FallBack::Terminated`].
/// - A candidate with no hop builder, or one that fails to build, writes
///   `Recovery { Skipped, reason }` and the next is tried.
/// - A built hop replaces `opts.provider`, `provider_name`, `model` and
///   `limits`, and drops the origin's model-specific Anthropic pins when its
///   model differs from the origin's ([`OriginPins`]). The
///   swap is sticky: every later turn uses `opts`. It writes
///   the hop's `model_limits` notice, then `Recovery { FellBack }`.
/// - When the last measured input is over the hop's compaction threshold,
///   the history is compacted first (not twice in one turn).
/// - When the conversation ends on an assistant message (content kept by a
///   rung-0 continuation that ran out of budget), the hop gets
///   `RECOVERY_RETRY_NOTE` as a user turn: a request must end on one.
///
/// The messages change only through `Compaction` and `UserMessage` events,
/// so replay stays in lockstep.
#[allow(clippy::too_many_arguments)]
async fn fall_back(
    writer: &mut JsonlWriter,
    opts: &mut Run,
    messages: &mut Vec<Message>,
    recovery: &mut crate::recovery::RecoveryState,
    outcome: &crate::outcome::Outcome,
    p: &crate::recovery::Policy,
    compaction_seq: &mut u32,
    compacted_this_turn: &mut bool,
    last_input_tokens: u32,
    origin: &OriginPins,
) -> Result<FallBack, RunError> {
    loop {
        if rupu_providers::credential_writes::terminating() {
            return Ok(FallBack::Terminated);
        }
        let Some((rung, entry)) = recovery.take_hop(
            &opts.recovery.chain,
            &opts.provider_name,
            &opts.model,
            p.rung1,
            p.rung2,
        ) else {
            return Ok(FallBack::Exhausted);
        };
        // `next_hop` resolves an unnamed entry's provider (to the origin).
        let provider_name = entry
            .provider
            .clone()
            .unwrap_or_else(|| opts.provider_name.clone());
        let built = match opts.recovery.hop_builder.clone() {
            None => Err("no hop builder in this context".to_string()),
            Some(builder) => builder.build(&provider_name, &entry.model).await,
        };
        // SIGTERM during the build: the hop is never announced or used.
        if rupu_providers::credential_writes::terminating() {
            return Ok(FallBack::Terminated);
        }
        let hop = match built {
            Ok(hop) => hop,
            Err(reason) => {
                RecoveryEvent {
                    outcome_id: &outcome.id,
                    rung,
                    provider: Some(provider_name),
                    model: Some(entry.model.clone()),
                    reason: Some(reason),
                    ..Default::default()
                }
                .write(writer, RecoveryAction::Skipped)?;
                writer.flush()?;
                continue;
            }
        };
        opts.provider = hop.provider;
        opts.provider_name = hop.provider_name;
        opts.model = hop.model;
        opts.limits = hop.limits;
        origin.apply_to(opts);
        writer.write(&Event::Notice {
            kind: "model_limits".into(),
            message: opts.limits.describe(&opts.provider_name, Utc::now()),
        })?;
        let (hop_provider, hop_model) = (opts.provider_name.clone(), opts.model.clone());
        let event = || RecoveryEvent {
            outcome_id: &outcome.id,
            rung,
            provider: Some(hop_provider.clone()),
            model: Some(hop_model.clone()),
            ..Default::default()
        };
        event().write(writer, RecoveryAction::FellBack)?;
        writer.flush()?;

        let mut messages_changed = false;
        let over_threshold = opts
            .limits
            .compact_threshold()
            .is_some_and(|t| u64::from(last_input_tokens) > t);
        // No summariser call once SIGTERM has arrived: the next call
        // attempt closes the run.
        if over_threshold
            && !*compacted_this_turn
            && !rupu_providers::credential_writes::terminating()
        {
            let run_id = opts.id.run_id.clone();
            if compact_context(
                messages,
                opts,
                &run_id,
                *compaction_seq + 1,
                writer,
                last_input_tokens.max(1),
            )
            .await
            {
                *compaction_seq += 1;
                *compacted_this_turn = true;
                messages_changed = true;
                event().write(writer, RecoveryAction::Compacted)?;
            }
        }
        if messages.last().is_some_and(|m| m.role == Role::Assistant) {
            let note = crate::recovery::recovery_retry_note(
                &outcome.title,
                &opts.provider_name,
                &opts.model,
            );
            push_user_turn(messages, &note);
            writer.write(&Event::UserMessage { content: note })?;
            messages_changed = true;
        }
        writer.flush()?;
        return Ok(FallBack::Hopped { messages_changed });
    }
}

/// The malformed-tool correction note for a `malformed_tool_call` stop.
fn malformed_correction(stop: &Stop) -> String {
    let detail = |key: &str| {
        stop.wire
            .details
            .as_ref()
            .and_then(|d| d.get("malformed_tool"))
            .and_then(|m| m.get(key))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    crate::recovery::malformed_note(
        &detail("name").unwrap_or_else(|| "unknown".to_string()),
        &detail("error").unwrap_or_else(|| "invalid arguments".to_string()),
    )
}

/// `\n\nYour call sign in this run is `heron#3` (crew `jade-reef`). ...` --
/// `None` for anything that isn't a member codename.
pub(crate) fn call_sign_line(codename: &str) -> Option<String> {
    let c: rupu_codename::Codename = codename.parse().ok()?;
    if c.segments.is_empty() {
        return None;
    }
    Some(format!(
        "\n\nYour call sign in this run is `{}` (crew `{}`). Sign any comments, issues or PR notes you post with it.",
        c.leaf(),
        c.crew
    ))
}

/// What the run is asked: the user turn, and the conversation it continues.
#[derive(Debug, Clone, Default)]
pub struct UserTurn {
    /// Frozen operator-selected project context, separate from the visible prompt.
    pub project_notes: Option<crate::project_notes::PreparedProjectNotes>,
    /// The user message. EMPTY means "seed-only": `initial_messages` is a
    /// complete, ready-to-send conversation and nothing is appended (unless
    /// `continue_prompt` is set).
    pub message: String,
    /// An operator's prompt to a continuation (`rupu run --continue <id>
    /// <prompt>`, [`crate::continuation::apply_prompted_continuation`]):
    /// sent after `message` (the continuation note, or nothing) as its own
    /// user-message event, so both join one user turn through
    /// [`push_user_turn`] — the rule replay applies to each event. `None` for
    /// every other run.
    pub continue_prompt: Option<String>,
    /// Existing conversation state to prepend before `message`. Empty for
    /// one-shot runs.
    pub initial_messages: Vec<Message>,
    /// Path of a transcript whose replay-reconstruction equals
    /// `initial_messages` byte-exact (spec §3 seed dedup rule). When set,
    /// the Seed event stores this reference instead of re-embedding the
    /// messages; the caller owns that invariant and replay verifies it via
    /// the recorded sha256. `None` → the seed is embedded inline in full.
    pub seed_source: Option<PathBuf>,
    /// Absolute turn index for the first turn in this run.
    pub turn_index_offset: u32,
    /// The skills the conversation this run continues had loaded (spec
    /// 2026-10-12 §6): the run starts with them as its loaded set, so its
    /// compactions re-attach them.
    pub loaded_skills: Vec<LoadedSkill>,
    /// Skills the operator invoked for this turn (spec 2026-10-12 §5.2):
    /// their bodies are in `message`. Each is recorded as loaded at run
    /// start and joins the loaded set.
    pub operator_loads: Vec<OperatorLoad>,
    /// Skills the conversation was given that can no longer be (spec
    /// 2026-10-12 §5.1: a session's frozen set, thawed for this turn): each
    /// is reported at run start, and the run goes on without it.
    pub missing_skills: Vec<rupu_skills::MissingSkill>,
    /// Messages delivered into the conversation this run continues that no
    /// model call saw (its run stopped first): [`RunExit::unseen_messages`].
    /// This run's first model call sees them, and writes their receipts.
    pub unseen_messages: Vec<String>,
}

/// A skill an operator injected into a turn's message, at the version
/// injected.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OperatorLoad {
    pub name: String,
    pub layer: String,
    pub content_hash: String,
    pub base_dir: String,
}

impl UserTurn {
    /// A fresh one-shot turn.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    /// The user messages this turn sends, in order: `message`, then
    /// `continue_prompt` — each a `user_message` event, the empty ones left
    /// out.
    pub fn user_messages(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.message.as_str())
            .chain(self.continue_prompt.as_deref())
            .filter(|m| !m.is_empty())
    }
}

/// The agent's request knobs, as they apply to the model the run starts on.
/// A fallback hop onto another model drops the model-specific ones
/// (`context_window`, `anthropic_*`); `effort` and `thinking_display` are
/// provider-generic and stay.
#[derive(Debug, Clone, Default)]
pub struct AgentPins {
    /// Reasoning / thinking effort level for every turn. Provider-specific
    /// translation (Anthropic `thinking.budget_tokens` / `thinking.type:adaptive`,
    /// OpenAI/Copilot `reasoning.effort`, Gemini `thinkingBudget`).
    pub effort: Option<rupu_providers::model_tier::ThinkingLevel>,
    /// Reasoning display hint (`thinking.display`). Honored by Anthropic
    /// adaptive models only.
    pub thinking_display: Option<rupu_providers::types::ThinkingDisplay>,
    /// Desired context-window tier. The Anthropic api-key path uses this to
    /// gate the `context-1m-2025-08-07` beta header; other providers ignore it.
    pub context_window: Option<rupu_providers::model_tier::ContextWindow>,
    /// Cross-provider output-format hint. Anthropic emits as
    /// `output_config.format`; OpenAI emits as `response_format.type`;
    /// other providers ignore.
    pub output_format: Option<rupu_providers::types::OutputFormat>,
    /// JSON Schema for Anthropic structured outputs (`AgentSpec::output_schema`).
    pub output_schema: Option<serde_json::Value>,
    /// Anthropic-only soft cap on output tokens (model self-paces).
    pub anthropic_task_budget: Option<u32>,
    /// Anthropic-only auto context-pruning strategy.
    pub anthropic_context_management: Option<rupu_providers::types::ContextManagement>,
    /// Anthropic-only fast-mode toggle (account-gated).
    pub anthropic_speed: Option<rupu_providers::types::Speed>,
    /// OpenAI Daybreak `cyber` access program (openai-codex only). Emitted as
    /// the Responses API `access_programs: { cyber: <value> }`. Model-specific
    /// (the right value depends on the model), so a fallback hop onto another
    /// model drops it. Ignored by other providers.
    pub openai_cyber: Option<rupu_providers::types::CyberAccessProgram>,
}

/// How a run's reply streams are shown.
#[derive(Clone, Default)]
pub struct StreamOpts {
    /// If true, don't render tokens as they arrive and don't write
    /// `AssistantDelta`/`ThinkingDelta` transcript events while a reply
    /// streams (the transcript keeps its final-message-only shape). A
    /// discarded turn has no final message, so its text is written as
    /// `AssistantDelta`s once the reply is in. Display only: the request still
    /// streams on the wire, so a long response cannot hit the HTTP request
    /// timeout and the full output cap applies. Used by --no-stream.
    pub no_stream: bool,
    /// If true, suppress stdout writes from the streaming code path. The
    /// provider's text deltas still flow into the JSONL transcript writer;
    /// only the `print!`/`println!` calls used by the legacy line-stream UI
    /// are skipped. Every production launch sets it: their printers read the
    /// transcript.
    pub suppress_stdout: bool,
    /// Invoked for live stream events while the provider is generating.
    /// Used by session attach to surface real-time usage/progress without
    /// changing transcript schema.
    pub on_stream_event: Option<OnStreamEventCallback>,
}

/// Callbacks a launch site hangs on the run.
#[derive(Clone, Default)]
pub struct Hooks {
    /// Invoked after each tool call is decided (and run): the workflow
    /// step's `tool_audit` writer.
    pub on_tool_call: Option<OnToolCallCallback>,
    /// Per-LLM-call usage hook (spec 2026-09-29 §3.3). Invoked synchronously
    /// once per billed call — normal turns AND the compaction summariser —
    /// alongside its transcript `Usage` event and before any early exit, so
    /// no billed call can be missed: a normal turn's hook fires just BEFORE
    /// its `Usage` write (a failed write, which aborts the run, still leaves
    /// the call reported); the compaction hook fires after its best-effort
    /// write, whose failure is only logged. Must be cheap and must never
    /// panic; it appends the run's usage ledger.
    pub on_usage: Option<OnUsageCallback>,
}

/// Inputs to a single agent run, as the run assembler
/// (`rupu_runtime::assembly`) builds them: who the run is (its identity, on
/// `tool_context`), what it is asked, what it runs on and what it may call.
/// The identity is never written by the loop (spec 2026-10-07 W3, P6).
pub struct AgentRunOpts {
    /// The system prompt, assembled (the agent's prompt plus any suffix).
    /// The loop appends the coverage catalog, the findings guidance and the
    /// call-sign line.
    pub system_prompt: String,
    pub prompt: UserTurn,
    pub provider: Box<dyn LlmProvider>,
    /// Resolved model limits (spec 2026-09-30 §5): the request `max_tokens`
    /// (`output`), the compaction threshold (`compact_threshold()`), and the
    /// run-start notice. Tests use `ModelLimits::unknown()` / `fixed(..)`.
    pub limits: rupu_providers::model_limits::ModelLimits,
    /// Recovery ladder inputs (spec 2026-10-01 §5–§6). Default: no fallback
    /// chain and no hop builder — rungs 1 and 2 are unavailable, rung 0
    /// still applies.
    pub recovery: crate::recovery::RecoveryOpts,
    /// The run's permission policy: its mode and, for an interactive run,
    /// the operator prompter. Every tool call is decided by it from the
    /// tool's declared effect.
    pub permission: PermissionPolicy,
    /// What the model may call (W2), resolved by
    /// [`crate::grant::resolve_run_grant`] over the services
    /// `tool_context` provides. The run's tool registry is built from it and
    /// nothing else.
    pub grant: ResolvedGrant,
    /// Where tool aliases resolve: [`AliasScope::FlowLead`] for an
    /// agentiflow lead (`coverage.status` → `goal.coverage`), else
    /// [`AliasScope::Everywhere`].
    pub alias_scope: AliasScope,
    /// The run's identity, workspace and services.
    pub tool_context: ToolContext,
    pub pins: AgentPins,
    /// Coverage concerns. When `Some`, the runner flattens the catalog,
    /// writes a snapshot, offers the coverage tools, and appends the
    /// catalog to the system prompt.
    pub concerns: Option<RunConcerns>,
    pub max_turns: u32,
    pub stream: StreamOpts,
    pub hooks: Hooks,
    /// Cooperative pause signal. When `Some` and the token is cancelled,
    /// the loop stops at the next safe boundary — after the in-flight
    /// stream is dropped (partial assistant text is discarded, not
    /// committed) or after a running tool finishes and its result is
    /// recorded — and `run_agent` returns a `RunResult` with
    /// `paused == true` instead of erroring. A resume is just another
    /// `run_agent` call seeded with the persisted transcript messages.
    pub pause: Option<tokio_util::sync::CancellationToken>,
    /// Pre-turn collectors (spec §8). Empty = no injection. Run off the
    /// async runtime via spawn_blocking.
    pub collectors: Vec<std::sync::Arc<dyn crate::collector::TurnCollector>>,
    pub transcript_path: PathBuf,
}

impl AgentRunOpts {
    /// Who the run is.
    pub fn identity(&self) -> &RunIdentity {
        &self.tool_context.identity
    }
}

/// The run as the loop drives it: the options, plus the provider and model
/// now serving it — a fallback hop moves those (the identity keeps the ones
/// the run started on).
struct Run {
    id: Arc<RunIdentity>,
    provider_name: String,
    model: String,
    system_prompt: String,
    prompt: UserTurn,
    provider: Box<dyn LlmProvider>,
    limits: rupu_providers::model_limits::ModelLimits,
    recovery: crate::recovery::RecoveryOpts,
    permission: PermissionPolicy,
    grant: ResolvedGrant,
    alias_scope: AliasScope,
    tool_context: ToolContext,
    pins: AgentPins,
    concerns: Option<RunConcerns>,
    max_turns: u32,
    stream: StreamOpts,
    hooks: Hooks,
    pause: Option<tokio_util::sync::CancellationToken>,
    collectors: Vec<std::sync::Arc<dyn crate::collector::TurnCollector>>,
    transcript_path: PathBuf,
    /// The skills whose bodies the model was given, most recently loaded
    /// last, one entry per name.
    loaded_skills: Vec<LoadedSkill>,
    /// Messages in `messages` that no model call has seen yet: their
    /// receipts are written after the next call.
    unseen_messages: Vec<String>,
}

/// A skill whose body entered the conversation, at the version it had.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoadedSkill {
    pub name: String,
    pub content_hash: String,
}

impl Run {
    fn new(opts: AgentRunOpts) -> Self {
        let AgentRunOpts {
            system_prompt,
            prompt,
            provider,
            limits,
            recovery,
            permission,
            grant,
            alias_scope,
            mut tool_context,
            pins,
            concerns,
            max_turns,
            stream,
            hooks,
            pause,
            collectors,
            transcript_path,
        } = opts;
        // A child run a tool call starts asks the run's own operator.
        tool_context.services.prompter = permission.prompter().cloned();
        tool_context.services.authorizer = permission.authorizer().cloned();
        let id = Arc::clone(&tool_context.identity);
        let loaded_skills = prompt.loaded_skills.clone();
        let unseen_messages = prompt.unseen_messages.clone();
        Self {
            provider_name: id.provider.clone(),
            model: id.model.clone(),
            id,
            system_prompt,
            prompt,
            provider,
            limits,
            recovery,
            permission,
            grant,
            alias_scope,
            tool_context,
            pins,
            concerns,
            max_turns,
            stream,
            hooks,
            pause,
            collectors,
            transcript_path,
            loaded_skills,
            unseen_messages,
        }
    }

    /// The owning workflow step, `""` outside a workflow (the
    /// `on_tool_call` contract).
    fn step(&self) -> &str {
        self.id.step_id.as_deref().unwrap_or("")
    }

    /// A session's own turn — not a sub-agent it dispatched, which reports
    /// under the session's surface but has no session of its own to send to.
    fn session_turn(&self) -> bool {
        self.id.surface == Surface::Session && self.id.parent.is_none()
    }

    fn workspace_path(&self) -> &std::path::Path {
        &self.tool_context.workspace.path
    }
}

/// Outcome of a finished run.
pub struct RunResult {
    pub status: RunStatus,
    pub turns: u32,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    /// Sum of the provider-reported cached input tokens across the run's
    /// turns (compaction summariser calls excluded, like the other totals).
    pub total_tokens_cached: u64,
    pub final_messages: Vec<Message>,
    /// `true` when the run stopped at a cooperative pause boundary rather
    /// than completing or erroring (see [`AgentRunOpts::pause`]). The
    /// transcript / `final_messages` are persisted through the last
    /// complete message or tool result, ready to seed a resume. On a
    /// paused outcome `status` is [`RunStatus::Aborted`] for transcript
    /// compatibility; callers (the orchestrator) map `paused` to their
    /// own `RunStatus::Paused`.
    pub paused: bool,
    /// Human-readable reason the run ended, when it did not end cleanly:
    /// `Some("max turns (N) reached")` for a budget bust, `Some("paused")`
    /// for a cooperative pause, `None` for a normal completion. Mirrors the
    /// transcript's `RunComplete.error`.
    ///
    /// This exists because a run that ends badly can still return `Ok`: an
    /// `Err` from [`run_agent`] means the loop could not proceed at all
    /// (transport/provider/io), while a max-turns bust is a run that ran and
    /// finished — badly. Callers must not read `Result::is_ok()` as "the
    /// agent did its job"; see [`RunResult::terminal_error`].
    pub error: Option<String>,
    /// `opts.limits` as the run ended, including any limit learned from an
    /// overflow error (spec §7). Sessions persist this.
    pub final_limits: rupu_providers::model_limits::ModelLimits,
    /// The typed outcome the run failed on, when it failed on one (spec
    /// 2026-10-01 §5). Mirrors the transcript's `RunComplete.outcome`;
    /// `None` for a success and for failures that are not outcomes
    /// (max turns, a pause).
    pub outcome: Option<rupu_transcript::OutcomeRecord>,
    /// The skills loaded into the conversation as the run ended, most
    /// recently loaded last: what a paused run's resume starts with.
    pub loaded_skills: Vec<LoadedSkill>,
}

impl RunResult {
    /// The run's OWN terminal failure, if any — the check every caller that
    /// only pattern-matches `Ok(_)` was missing.
    ///
    /// Returns `None` for a clean completion and for a cooperative pause (a
    /// pause is neither success nor failure; callers branch on
    /// [`RunResult::paused`] FIRST and unwind into their own checkpoint).
    /// Otherwise returns the failure on the same [`RunError`] channel the
    /// `Err` arm already carries, so a caller can record it exactly the way
    /// it records a transport failure.
    pub fn terminal_error(&self) -> Option<RunError> {
        if self.paused {
            return None;
        }
        match self.status {
            RunStatus::Ok => None,
            status => Some(RunError::TerminalStatus {
                status,
                detail: self
                    .error
                    .clone()
                    .unwrap_or_else(|| "no reason recorded".to_string()),
                outcome: self.outcome.clone().map(Box::new),
            }),
        }
    }

    /// Why the run failed, without the rung-3 hint: the outcome's title and
    /// detail when it failed on an outcome, otherwise the error it recorded
    /// (e.g. `max turns (N) reached`). `None` when [`Self::terminal_error`]
    /// is `None`. For a reader that cannot act on the hint — a dispatching
    /// parent agent cannot `rupu run --continue` its child; the child's own
    /// transcript and run record keep the hint (`RunResult.error`).
    pub fn failure_reason(&self) -> Option<String> {
        self.terminal_error()?;
        Some(match &self.outcome {
            Some(o) => rupu_transcript::outcome::outcome_body(o),
            None => self
                .error
                .clone()
                .unwrap_or_else(|| "no reason recorded".to_string()),
        })
    }
}

/// Await a cooperative pause signal. Resolves when the token is cancelled;
/// never resolves when there is no token (so a `select!` arm using it is
/// inert on the no-pause path — today's behavior).
async fn wait_pause(pause: &Option<tokio_util::sync::CancellationToken>) {
    match pause {
        Some(t) => t.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// Stop is run-scoped and distinct from workflow pause. Both stop provider
/// calls; only the exact session Stop token may interrupt opted-in tools.
async fn wait_stop(
    pause: &Option<tokio_util::sync::CancellationToken>,
    cancel: &Option<tokio_util::sync::CancellationToken>,
) {
    tokio::select! {
        _ = wait_pause(pause) => {},
        _ = wait_pause(cancel) => {},
    }
}

fn is_stopping(
    pause: &Option<tokio_util::sync::CancellationToken>,
    cancel: &Option<tokio_util::sync::CancellationToken>,
) -> bool {
    is_paused(pause) || is_paused(cancel)
}

/// Whether the pause token is currently set. Used at the after-tool
/// boundary to decide whether to stop before the next turn.
fn is_paused(pause: &Option<tokio_util::sync::CancellationToken>) -> bool {
    pause.as_ref().is_some_and(|t| t.is_cancelled())
}

/// Result of a single provider call attempt inside the retry loop.
enum CallStep {
    Ok(Box<LlmResponse>),
    Err(rupu_providers::ProviderError),
    /// The pause token fired while the provider call was in flight; the
    /// in-flight stream was dropped and any partial text discarded.
    Paused,
}

/// Outcome of the provider-call retry loop for one turn.
enum CallOutcome {
    Response(Box<LlmResponse>),
    Paused,
}

/// Terminal outcome of the turn loop. `Paused` is a cooperative-pause
/// outcome (not an error); the caller maps it to a paused `RunResult`.
///
/// `Status`'s second field is the human-readable reason for a NON-`Ok`
/// terminal status. It is not decoration: a run that busts `max_turns`
/// returns `Ok(RunResult { status: Error, .. })` — an `Err` is reserved
/// for transport/provider failures — so this string is the only place the
/// "why" survives out of the loop. It reaches both the transcript's
/// `RunComplete.error` and [`RunResult::terminal_error`], which the
/// orchestrator turns into the step's recorded failure message.
///
/// `Status`'s third field is the typed outcome a failed run ended on; it
/// feeds `RunComplete.outcome` and [`RunResult::outcome`].
enum LoopOutcome {
    Status(
        RunStatus,
        Option<String>,
        Option<rupu_transcript::OutcomeRecord>,
    ),
    Paused,
}

/// Drive one agent run to completion. Writes a JSONL transcript at
/// `opts.transcript_path` and returns turn/token counts on success.
pub async fn run_agent(opts: AgentRunOpts) -> Result<RunResult, RunError> {
    run_agent_with_limits(opts).await.0
}

/// [`run_agent`], plus the run's final `opts.limits` on EVERY exit path —
/// `Err` included. A limit learned from an overflow error (spec 2026-09-30
/// §7) is otherwise lost whenever the run then fails (trim exhaustion,
/// retries exhausted, …), because [`RunResult::final_limits`] only exists on
/// `Ok`. Sessions persist the returned value after every turn (§6.5).
pub async fn run_agent_with_limits(
    opts: AgentRunOpts,
) -> (
    Result<RunResult, RunError>,
    rupu_providers::model_limits::ModelLimits,
) {
    let e = run_agent_full(opts).await;
    (e.result, e.final_limits)
}

/// Everything a run hands back on EVERY exit path: the result, the limits
/// as the run ended (see [`run_agent_with_limits`]), and the conversation
/// as the runner last held it — on a failure too, so a caller can keep a
/// session's history when the run fails (spec 2026-10-01 §5).
pub struct RunExit {
    pub result: Result<RunResult, RunError>,
    pub final_limits: rupu_providers::model_limits::ModelLimits,
    pub messages: Vec<Message>,
    /// The skills loaded into the conversation as the run ended, most
    /// recently loaded last: what a run that carries `messages` on (an
    /// agentiflow lead's next round) starts with.
    pub loaded_skills: Vec<LoadedSkill>,
    /// Messages delivered into `messages` that no model call saw (the run
    /// stopped first): a run that carries `messages` on is given them as
    /// [`UserTurn::unseen_messages`], so its first call writes their
    /// receipts.
    pub unseen_messages: Vec<String>,
}

/// [`run_agent_with_limits`], plus the run's final conversation.
pub async fn run_agent_full(opts: AgentRunOpts) -> RunExit {
    let mut opts = Run::new(opts);
    let mut messages: Vec<Message> = Vec::new();
    let result = run_agent_inner(&mut opts, &mut messages).await;
    // The children it never joined are stopped (W7 §3.6), however the run
    // ended: recorded `interrupted` when it paused or its process is being
    // stopped by a signal (whoever continues it continues them), else
    // `abandoned`.
    if let Some(launcher) = opts.tool_context.services.launcher.clone() {
        let how = match &result {
            // Explicit Stop is terminal for this run's unjoined children. A
            // later user message must not silently continue interrupted work.
            _ if is_paused(&opts.tool_context.services.active_run_cancel) => {
                rupu_tools::ParentEnd::OperatorStopped
            }
            _ if rupu_providers::credential_writes::stopped_by_signal() => {
                rupu_tools::ParentEnd::Paused
            }
            Ok(r) if r.paused => rupu_tools::ParentEnd::Paused,
            Ok(r) if r.terminal_error().is_none() => rupu_tools::ParentEnd::Completed,
            _ => rupu_tools::ParentEnd::Failed,
        };
        launcher.finish(&opts.id, how).await;
    }
    RunExit {
        result,
        final_limits: opts.limits.clone(),
        messages,
        loaded_skills: opts.loaded_skills.clone(),
        unseen_messages: std::mem::take(&mut opts.unseen_messages),
    }
}

struct QueueExecutionGuard(Option<Arc<dyn rupu_tools::work_queue::WorkQueuePort>>);
impl Drop for QueueExecutionGuard {
    fn drop(&mut self) {
        if let Some(queue) = &self.0 {
            queue.finish_execution();
        }
    }
}

async fn run_agent_inner(
    opts: &mut Run,
    messages: &mut Vec<Message>,
) -> Result<RunResult, RunError> {
    let _queue_execution = QueueExecutionGuard(opts.tool_context.services.work_queue.clone());
    // Truncate/create a fresh, empty transcript, then hold an
    // APPEND-mode writer for the rest of the run. This is deliberate,
    // not equivalent-by-accident to `JsonlWriter::create`: the
    // orchestrator's `step_factory` wraps `on_tool_call` to
    // independently append `Event::ToolAudit` lines to this SAME path
    // via `JsonlWriter::append` on every tool dispatch (see
    // `OnToolCallCallback`'s doc). `JsonlWriter`'s own docs warn that
    // two writers on the same *non-append* file corrupt it — a
    // non-append `File` tracks its own write cursor independently of
    // any other fd's writes, so a second writer's insert silently gets
    // overwritten by this writer's next flush. Opening in O_APPEND
    // mode on BOTH sides makes every `write()` land atomically at the
    // current end-of-file regardless of buffering/flush timing, so the
    // two writers can safely interleave.
    JsonlWriter::create(&opts.transcript_path)?;
    let mut writer = JsonlWriter::append(&opts.transcript_path)?;
    let started = Instant::now();

    // What the model may call (W2), resolved by the run's assembly over the
    // services it provides. The registry is built from it and nothing else
    // (below), and it is written to the transcript.
    let findings_opts = opts
        .tool_context
        .services
        .findings
        .clone()
        .unwrap_or_default();
    let grant = opts.grant.clone();

    // Coverage harness: flatten catalog, write snapshot, spawn writer.
    // The handle is kept separate so it can be consumed (shutdown) at each
    // exit point, including early returns on provider/operator errors.
    let (coverage, coverage_handle): (Option<CoverageBundle>, Option<CoverageWriterHandle>) =
        if let Some(RunConcerns {
            block,
            full_mode_max_concerns,
        }) = opts.concerns.clone()
        {
            let catalog = flatten(&block)
                .map_err(|e| RunError::Coverage(format!("flatten coverage catalog: {e}")))?;
            let resolved_scope = opts.id.scope();
            // The ledger every coverage/findings tool of this run writes.
            let paths = rupu_tools::ledger::paths(&opts.tool_context);
            paths
                .ensure_dir()
                .map_err(|e| RunError::Coverage(format!("ensure coverage dir: {e}")))?;
            write_snapshot(&catalog, &paths.catalog)
                .map_err(|e| RunError::Coverage(format!("write catalog snapshot: {e}")))?;
            // Infallible: a stream problem is logged, never fails the run.
            rupu_coverage::stream_catalog(&paths, &catalog);
            // Capture a run manifest describing this run's defining inputs.
            // This is the single all-surfaces seam (workflow / agent /
            // autoflow / session all reach run_agent), so every run becomes
            // replay-describable. Failure to write the manifest must not
            // abort the run — log and continue.
            let surface = opts.id.surface.coverage();
            let manifest = rupu_coverage::RunManifest {
                run_id: opts.id.run_id.clone(),
                started_at: chrono::Utc::now(),
                surface,
                agent_name: opts.id.agent.clone(),
                provider: opts.provider_name.clone(),
                model: opts.model.clone(),
                permission_mode: opts.permission.mode().as_str().to_string(),
                user_prompt: opts.prompt.user_messages().collect::<Vec<_>>().join("\n\n"),
                concerns: block.clone(),
                scope_name: resolved_scope.to_string(),
                workspace_path: opts.workspace_path().to_path_buf(),
                continued_from: crate::continuation::continued_from(&opts.prompt)
                    .map(|p| p.display().to_string()),
                skills: opts.id.launch_skills.clone(),
                preload_skills: opts.id.launch_preload_skills.clone(),
            };
            if let Err(e) = rupu_coverage::append_manifest(&paths, &manifest) {
                tracing::warn!(error = %e, "failed to write coverage run manifest");
            }
            let handle = CoverageWriterHandle::spawn(paths.clone())
                .map_err(|e| RunError::Coverage(format!("spawn coverage writer: {e}")))?;
            let prompt_section = render_prompt_section(&catalog, full_mode_max_concerns);
            let bundle = CoverageBundle {
                catalog: Arc::new(catalog),
                prompt_section,
            };
            (Some(bundle), Some(handle))
        } else {
            (None, None)
        };

    // Append catalog prompt section to system prompt when coverage is active.
    if let Some(bundle) = &coverage {
        opts.system_prompt.push_str("\n\n");
        opts.system_prompt.push_str(&bundle.prompt_section);
        // The `coverage.*` tools read the concern catalog from the context.
        opts.tool_context.services.coverage_catalog = Some(bundle.catalog.clone());
    }

    // The ledger the findings/coverage tools write: ensured once, up front,
    // so a run's first record never races its directory.
    if grant.entries.values().any(|e| {
        let n = &e.descriptor.needs;
        n.contains(&Service::Findings) || n.contains(&Service::Coverage)
    }) && coverage.is_none()
    {
        rupu_tools::ledger::paths(&opts.tool_context)
            .ensure_dir()
            .map_err(|e| RunError::Coverage(format!("ensure findings dir: {e}")))?;
    }

    // The run's tool registry: one loop over the grant and its exact catalog
    // snapshot, binding metadata and bodies before provider work.
    let mut registry = ToolRegistry::with_alias_scope(opts.alias_scope);
    for entry in grant.entries.values() {
        let name = entry.canonical.as_str();
        match grant.catalog.body(name, &opts.tool_context) {
            Some(t) => registry.insert_bound(t),
            None => {
                // The grant offered a tool whose services this run
                // provides, yet nothing here can build it: the service
                // accounting in `ToolServices::provided` is wrong. Fail
                // before the run starts rather than drop a tool the grant
                // says it offers.
                if let Some(h) = coverage_handle {
                    h.shutdown().await;
                }
                return Err(RunError::ToolGrant(format!(
                    "`{name}` is granted but this run has no implementation for it"
                )));
            }
        }
    }

    // Findings contract for this run. Resolved before `RunStart` is written
    // so the guidance is part of the recorded system prompt.
    if grant.offers(rupu_tools::findings::report::DESCRIPTOR.name) {
        if let Some(g) = rupu_coverage::report::guidance(&findings_opts) {
            opts.system_prompt.push_str("\n\n");
            opts.system_prompt.push_str(&g);
        }
    }

    if let Some(line) = opts.id.codename.as_deref().and_then(call_sign_line) {
        opts.system_prompt.push_str(&line);
    }

    writer.write(&Event::RunStart {
        run_id: opts.id.run_id.clone(),
        workspace_id: opts.tool_context.workspace.id.clone(),
        agent: opts.id.agent.clone(),
        provider: opts.provider_name.clone(),
        model: opts.model.clone(),
        started_at: Utc::now(),
        mode: run_mode(opts.permission.mode()),
        schema: Some(2),
        system_prompt: Some(opts.system_prompt.clone()),
        codename: opts.id.codename.clone(),
        // Always recorded: `null` when the run has no customer, so a
        // later assignment of the project never re-attributes it.
        customer: Some(opts.tool_context.services.customer.clone()),
        launch_skills: opts.id.launch_skills.clone(),
        launch_preload_skills: opts.id.launch_preload_skills.clone(),
        launch_args: opts.id.launch_args.clone(),
    })?;
    if let Some(queue) = &opts.tool_context.services.work_queue {
        writer.write(&Event::Notice {
            kind: "work_queue_execution".into(),
            message: serde_json::json!(queue.actor()).to_string(),
        })?;
    } else if let Some(reason) = &opts.tool_context.services.work_queue_unavailable_reason {
        writer.write(&Event::Notice {
            kind: "work_queue_unavailable".into(),
            message: reason.clone(),
        })?;
    }
    // One notice per run, before the first turn: what the run resolved, and
    // where each number came from (spec 2026-09-30 §6.6).
    writer.write(&Event::Notice {
        kind: "model_limits".into(),
        message: opts.limits.describe(&opts.provider_name, Utc::now()),
    })?;
    write_tool_grant(&mut writer, &grant)?;
    if let Some(skills) = &opts.tool_context.services.skills {
        write_skill_index(&mut writer, skills)?;
    }
    for m in &opts.prompt.missing_skills {
        writer.write(&Event::Notice {
            kind: "skill_missing".into(),
            message: format!(
                "skill {} ({}) is not available to this run: {}",
                m.name,
                m.layer.as_str(),
                m.reason
            ),
        })?;
    }
    seed_loaded_skills(
        &mut writer,
        opts.tool_context.services.skills.as_deref(),
        &opts.prompt.missing_skills,
        &mut opts.loaded_skills,
    )?;
    record_operator_loads(
        &mut writer,
        &opts.prompt.operator_loads,
        &mut opts.loaded_skills,
    )?;
    writer.flush()?;

    // Wire coverage into tool context. Attribution needs nothing here: the
    // identity on the tool context was set, once, by the run's assembly.
    if let Some(h) = &coverage_handle {
        opts.tool_context.services.coverage_writer = Some(h.writer.clone());
    }

    // Deterministic, once-per-run validation of the agent's `thinkingDisplay`
    // against the model it will run on (reasoning display is an Anthropic
    // adaptive-model knob; a request that can't honor it degrades silently, so
    // surface the misconfiguration instead).
    for w in rupu_providers::anthropic::thinking_display_warnings(
        &opts.model,
        opts.pins.thinking_display,
    ) {
        tracing::warn!(agent = %opts.id.agent, model = %opts.model, "{w}");
    }

    let tool_defs = registry.to_tool_definitions();

    *messages = opts.prompt.initial_messages.clone();
    if !opts.prompt.initial_messages.is_empty() {
        let (source_transcript, inline) = match &opts.prompt.seed_source {
            // Stored once at the source; this transcript keeps a verifiable
            // reference instead of the 1000th copy.
            Some(src) => (Some(src.display().to_string()), None),
            None => (
                None,
                Some(serde_json::to_value(&opts.prompt.initial_messages).unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "failed to serialize seed messages for transcript");
                    serde_json::Value::Null
                })),
            ),
        };
        writer.write(&Event::Seed {
            message_count: opts.prompt.initial_messages.len() as u32,
            sha256: seed_sha256(&opts.prompt.initial_messages),
            source_transcript,
            messages: inline,
        })?;
    }
    // Conditional user-turn append. An EMPTY `user_message` means "seed-only":
    // `initial_messages` is a complete, ready-to-send conversation (e.g. the
    // orchestrator resuming a tool-boundary pause, where the seed already ends
    // in a `tool_result` that pairs with the preceding assistant `tool_use`, or
    // a continuation whose seed already ends in the continuation note), and
    // nothing is appended. A non-empty `user_message` goes through
    // `push_user_turn`: it becomes a new user turn, or — when the seed ends in
    // a user turn, as after a tool turn — joins that turn rather than creating
    // two consecutive user messages, which providers reject.
    //
    // A continuation's operator prompt (`continue_prompt`) follows as a second
    // user-message event through the same rule, so it joins the note's turn.
    for content in opts.prompt.user_messages() {
        push_user_turn(messages, content);
        writer.write(&Event::UserMessage {
            content: content.to_string(),
        })?;
    }
    if let Some(notes) = &opts.prompt.project_notes {
        notes
            .validate_for(&opts.id.run_id, &opts.tool_context.workspace.id)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        push_user_turn(messages, &notes.input);
        writer.write(
            &notes
                .event()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
        )?;
    }
    writer.flush()?;
    let mut turn_idx: u32 = opts.prompt.turn_index_offset;
    let initial_turn_idx = turn_idx;
    let mut total_in: u64 = 0;
    let mut total_out: u64 = 0;
    let mut total_cached: u64 = 0;
    // Tools the operator chose "allow always" for, by canonical name (D6),
    // and whether the ask-without-operator notice has been written (D5).
    let mut allow_always = AllowAlways::default();
    let mut degraded_noticed = false;
    // Clone the cooperative pause token so it can be awaited in `select!`
    // arms without borrowing `opts` (which the provider call borrows
    // mutably). Cheap: `CancellationToken` is `Arc`-backed.
    let pause = opts.pause.clone();
    let active_run_cancel = opts.tool_context.services.active_run_cancel.clone();

    // -----------------------------------------------------------------------
    // Inner fallible block.  Every `?` inside here propagates out to
    // `inner_result`; the unconditional teardown below then runs on BOTH
    // success and error paths, guaranteeing the coverage writer is always
    // flushed before we return.
    // -----------------------------------------------------------------------
    let inner_result: Result<RunResult, RunError> = async {
        let mut compaction_seq = 0u32;
        // Input tokens the provider billed on the most recent completed turn;
        // calibrates an overflow-triggered compaction whose error message
        // carried no token count (spec §7).
        let mut last_turn_input_tokens: u32 = 0;
        // Rung-0 recovery state (spec 2026-10-01 §5.2): outcome ids, per-turn
        // budgets and the run's action cap.
        // Unnamed chain entries mean the provider the attempt started on.
        let mut recovery =
            crate::recovery::RecoveryState::with_origin(&opts.provider_name, &opts.model);
        // The origin model's request pins: a hop to another model drops them.
        let origin_pins = OriginPins::of(opts);
        // The turn a rung-0 continuation chain started on. Budgets are per
        // logical turn: a truncated answer and its continuations share one
        // budget, though each continuation is its own provider turn. Reset
        // once a turn moves on through tool calls.
        let mut chain_turn: Option<u32> = None;
        // The previous turn stopped on `pause_turn`: this turn's assistant
        // content joins that assistant message (spec §5.4; replay applies
        // the same merge from `Recovery { merge_into_previous }`).
        let mut merge_next_assistant = false;
        // What the collectors delivered: recorded, and awaiting receipts —
        // with what the run this one continues delivered but never saw a
        // model call for.
        let mut injections = InjectionLog::default();
        if let (Some(seed), Some(_)) = (
            &opts.prompt.seed_source,
            &opts.tool_context.services.message_space,
        ) {
            for id in unreceipted_messages(seed) {
                if !opts.unseen_messages.contains(&id) {
                    opts.unseen_messages.push(id);
                }
            }
        }
        let loop_outcome = 'turns: loop {
            if is_stopping(&pause, &active_run_cancel) {
                break 'turns LoopOutcome::Paused;
            }
            if turn_idx >= opts.max_turns {
                break 'turns LoopOutcome::Status(
                    RunStatus::Error,
                    Some(format!("max turns ({}) reached", opts.max_turns)),
                    None,
                );
            }
            writer.write(&Event::TurnStart { turn_idx })?;
            // Pre-model-call collector phase (spec §8). Empty collectors => no-op,
            // and `turn_messages` equals `messages.clone()` exactly as before.
            let turn_messages = if opts.collectors.is_empty() {
                messages.clone()
            } else {
                let pipeline = crate::collector::CollectorPipeline::new(
                    opts.collectors.clone(),
                    crate::collector::INJECTION_TOKEN_BUDGET,
                );
                let ctx = crate::collector::TurnContext {
                    run_id: opts.id.run_id.clone(),
                    codename: opts.id.codename.clone(),
                    participant: opts.id.agent.clone(),
                    turn_index: turn_idx,
                };
                // Run collectors off the async runtime; a panicking collector
                // degrades to "inject nothing this turn", never kills the run.
                let run_pipeline = pipeline.clone();
                let assembly = tokio::task::spawn_blocking(move || run_pipeline.run(&ctx))
                    .await
                    .unwrap_or_default();
                // Recorded in conversation order (spec F1a §6): each message
                // received, then the injection that carries it.
                let mut fresh: Vec<&crate::collector::Delivered> = Vec::new();
                for d in &assembly.once {
                    record_injection(&mut writer, d, &mut injections.received)?;
                    messages.push(d.message.clone()); // persist once-delivered injections
                    fresh.push(d);
                }
                let mut every_now = std::collections::HashSet::new();
                for d in &assembly.every_turn {
                    let key = (d.injection.source.clone(), d.injection.content.clone());
                    if !injections.every_turn.contains(&key) {
                        record_injection(&mut writer, d, &mut injections.received)?;
                        fresh.push(d);
                    }
                    every_now.insert(key);
                }
                injections.every_turn = every_now;
                let ids: Vec<String> = fresh
                    .iter()
                    .flat_map(|d| d.injection.messages.iter().map(|m| m.id.clone()))
                    .collect();
                if !ids.is_empty() {
                    for id in &ids {
                        if !opts.unseen_messages.contains(id) {
                            opts.unseen_messages.push(id.clone());
                        }
                    }
                    let fresh: Vec<crate::collector::Delivered> =
                        fresh.into_iter().cloned().collect();
                    injections.pending_seen = Some((pipeline, fresh, ids));
                }
                let mut tm = messages.clone();
                // transient for this turn only
                tm.extend(assembly.every_turn.into_iter().map(|d| d.message));
                tm
            };
            let mut req = LlmRequest {
                model: opts.model.clone(),
                system: Some(opts.system_prompt.clone()),
                messages: turn_messages,
                max_tokens: opts.limits.output.tokens,
                tools: tool_defs.clone(),
                cell_id: None,
                trace_id: None,
                thinking: opts.pins.effort,
                context_window: opts.pins.context_window,
                task_type: None,
                output_format: opts.pins.output_format,
                output_schema: opts.pins.output_schema.clone(),
                anthropic_task_budget: opts.pins.anthropic_task_budget,
                anthropic_context_management: opts.pins.anthropic_context_management,
                anthropic_speed: opts.pins.anthropic_speed,
                disable_prompt_cache: false,
                thinking_display: opts.pins.thinking_display,
                openai_cyber_access: opts.pins.openai_cyber,
            };
            let mut trim_attempts = 0u32;
            // Compact-on-overflow runs at most once per turn (spec §7); a
            // repeat overflow falls through to the trim loop.
            let mut overflow_compacted = false;
            // An `input + max_tokens > window` error lowers this request's
            // output cap and retries at most once per turn.
            let mut output_cap_lowered = false;
            // `LongContextUnavailable` falls back to the standard window and
            // retries at most once per turn.
            let mut long_context_fallback = false;
            // A compaction already ran this turn (on overflow, or the
            // proactive one after the reply): rung 0 never summarises the
            // same history twice in one turn.
            let mut compacted_this_turn = false;
            // The API refused the server-side fallback opt-in; the provider
            // has disabled it for the run, so the turn is retried once.
            let mut fallback_refusal_noted = false;
            let mut http_retries = 0u32;
            let call_outcome: CallOutcome = loop {
                if is_stopping(&pause, &active_run_cancel) {
                    break CallOutcome::Paused;
                }
                // No new LLM call once SIGTERM has arrived (nor a retry).
                if rupu_providers::credential_writes::terminating() {
                    return Err(terminated(
                        &mut writer,
                        &opts.id.run_id,
                        total_in + total_out,
                        started,
                    ));
                }
                let step: CallStep = if opts.stream.no_stream {
                    // `no_stream` only changes DISPLAY: the request still
                    // streams on the wire, so a long response cannot hit the
                    // HTTP request timeout and the discovered output cap needs
                    // no clamping. The sink is quiet — it forwards each event
                    // to `on_stream_event` (if set) but prints nothing and
                    // writes no `AssistantDelta`/`ThinkingDelta`, so the
                    // transcript keeps its final-message-only shape (a
                    // discarded turn's text is written afterwards, by
                    // `emit_discarded_blocks`).
                    let mut quiet = |ev: StreamEvent| {
                        if let Some(cb) = opts.stream.on_stream_event.as_ref() {
                            cb(ev);
                        }
                    };
                    // Race the stream against the pause token so a pause takes
                    // effect immediately rather than only after the provider
                    // returns; a dropped partial is never committed.
                    tokio::select! {
                        biased;
                        _ = wait_stop(&pause, &active_run_cancel) => CallStep::Paused,
                        r = opts.provider.stream(&req, &mut quiet) => match r {
                            Ok(x) => CallStep::Ok(Box::new(x)),
                            Err(e) => CallStep::Err(e),
                        },
                    }
                } else {
                    let suppress = opts.stream.suppress_stdout;
                    let mut stream_transcript_error: Option<rupu_transcript::WriteError> = None;
                    let mut on_event = |ev: StreamEvent| {
                        if let Some(cb) = opts.stream.on_stream_event.as_ref() {
                            cb(ev.clone());
                        }
                        match ev {
                            StreamEvent::TextDelta(chunk) => {
                                if !chunk.is_empty() && stream_transcript_error.is_none() {
                                    if let Err(err) = writer
                                        .write(&Event::AssistantDelta {
                                            content: chunk.clone(),
                                        })
                                        .and_then(|_| writer.flush())
                                    {
                                        stream_transcript_error = Some(err);
                                    }
                                }
                                if !suppress {
                                    use std::io::Write;
                                    print!("{chunk}");
                                    let _ = std::io::stdout().flush();
                                }
                            }
                            StreamEvent::UsageSnapshot(_) => {}
                            StreamEvent::ToolUseStart { .. } | StreamEvent::InputJsonDelta(_) => {}
                            StreamEvent::ReasoningDelta(chunk) => {
                                if !chunk.is_empty() && stream_transcript_error.is_none() {
                                    if let Err(err) = writer
                                        .write(&Event::ThinkingDelta {
                                            content: chunk.clone(),
                                        })
                                        .and_then(|_| writer.flush())
                                    {
                                        stream_transcript_error = Some(err);
                                    }
                                }
                            }
                        }
                    };
                    // Race the stream against the pause token. On pause the
                    // stream future is dropped mid-flight and the partial
                    // assistant text streamed so far is discarded: the assistant
                    // message is committed to `messages` only after a *complete*
                    // response (below), so no dangling partial is ever persisted.
                    let streamed = tokio::select! {
                        biased;
                        _ = wait_stop(&pause, &active_run_cancel) => None,
                        r = opts.provider.stream(&req, &mut on_event) => Some(r),
                    };
                    match streamed {
                        None => CallStep::Paused,
                        Some(result) => {
                            if result.is_ok() {
                                if !suppress {
                                    println!();
                                }
                                if let Some(err) = stream_transcript_error {
                                    return Err(RunError::Transcript(err));
                                }
                            }
                            match result {
                                Ok(x) => CallStep::Ok(Box::new(x)),
                                Err(e) => CallStep::Err(e),
                            }
                        }
                    }
                };
                match step {
                    CallStep::Ok(r) => break CallOutcome::Response(r),
                    CallStep::Paused => break CallOutcome::Paused,
                    CallStep::Err(e) => {
                        let e_str = e.to_string();
                        // The API refused `fallbacks: "default"` and the
                        // provider has stopped sending it: note it and retry
                        // once without it.
                        if matches!(e, rupu_providers::ProviderError::FallbackUnavailable { .. })
                            && !fallback_refusal_noted
                        {
                            fallback_refusal_noted = true;
                            writer.write(&Event::Notice {
                                kind: "server_side_fallback_disabled".into(),
                                message: "server-side fallback refused by the API — disabled for this run".into(),
                            })?;
                            writer.flush()?;
                            continue;
                        }
                        // The account has no extra-usage entitlement for 1M
                        // context, and the client has stopped sending the 1M
                        // beta. Fall back to the standard window and retry
                        // once; if the input is still too large, the server
                        // answers `prompt is too long` and the overflow
                        // handling below compacts.
                        if matches!(e, rupu_providers::ProviderError::LongContextUnavailable { .. })
                            && !long_context_fallback
                        {
                            use rupu_providers::model_limits::group_thousands;
                            long_context_fallback = true;
                            let before = opts.limits.input.tokens;
                            let clamped = opts.limits.clamp_input(STANDARD_CONTEXT_WINDOW);
                            writer.write(&Event::Notice {
                                kind: "model_limits_clamped".into(),
                                // The hint matters most on a session's later
                                // turns: the clamp is already persisted (no
                                // "input X → Y"), yet every run still sends
                                // one refused request first — and a session
                                // keeps the model and window it started with,
                                // so editing the agent won't reach it.
                                message: format!(
                                    "this account has no extra-usage entitlement for 1M context — using the {} window (1M beta disabled){} — remove `[1m]` from the model / `contextWindow: 1m` from the agent to skip this refused request each run{}",
                                    group_thousands(u64::from(STANDARD_CONTEXT_WINDOW)),
                                    if clamped {
                                        format!(
                                            "; input {} → {}",
                                            before.map_or("unknown".to_string(), |b| {
                                                group_thousands(u64::from(b))
                                            }),
                                            group_thousands(u64::from(STANDARD_CONTEXT_WINDOW)),
                                        )
                                    } else {
                                        String::new()
                                    },
                                    if opts.session_turn() {
                                        " (an existing session keeps the model and window it started with — start a new session to apply the change)"
                                    } else {
                                        ""
                                    }
                                ),
                            })?;
                            writer.flush()?;
                            continue;
                        }
                        // `input + max_tokens > window`: the input fits, the
                        // output reservation does not. Lower THIS request's
                        // cap and retry once; the input limit is untouched.
                        // When no useful cap is left, it falls through to the
                        // overflow handling below (compaction).
                        if !output_cap_lowered {
                            if let Some((cap, lowered)) = output_cap_overflow_of(&e)
                                .and_then(|c| Some((c, c.lowered_max_tokens()?)))
                            {
                                use rupu_providers::model_limits::group_thousands;
                                output_cap_lowered = true;
                                req.max_tokens = Some(lowered);
                                writer.write(&Event::Notice {
                                    kind: "model_limits_clamped".into(),
                                    message: format!(
                                        "output {} → {} for this request (provider error: input {} + max_tokens {} > {}); the input limit is unchanged",
                                        group_thousands(u64::from(cap.max_tokens)),
                                        group_thousands(u64::from(lowered)),
                                        group_thousands(u64::from(cap.input)),
                                        group_thousands(u64::from(cap.max_tokens)),
                                        group_thousands(u64::from(cap.window)),
                                    ),
                                })?;
                                writer.flush()?;
                                continue;
                            }
                        }
                        // The ladder's closing texts when this error ends at
                        // rung 3: `(RunComplete error, returned error)`.
                        let mut closing: Option<(String, String)> = None;
                        if let Some(overflow) = context_overflow_of(&e) {
                            // Learn the real limit, then compact once per turn
                            // (spec §7).
                            if !overflow_compacted {
                                overflow_compacted = true;
                                if let Some(max) = overflow.max.filter(|m| *m > 0) {
                                    let before = opts.limits.input.tokens;
                                    if opts.limits.clamp_input(max) {
                                        writer.write(&Event::Notice {
                                            kind: "model_limits_clamped".into(),
                                            message: format!(
                                                "input {} → {} (provider error); if this recurs, pin contextWindowTokens on the agent",
                                                before.map_or("unknown".to_string(), |b| {
                                                    rupu_providers::model_limits::group_thousands(
                                                        u64::from(b),
                                                    )
                                                }),
                                                rupu_providers::model_limits::group_thousands(
                                                    u64::from(max)
                                                ),
                                            ),
                                        })?;
                                        writer.flush()?;
                                    }
                                }
                                let run_id_clone = opts.id.run_id.clone();
                                let calibration =
                                    overflow.tokens.unwrap_or(last_turn_input_tokens).max(1);
                                // The summariser is an LLM call too: none once
                                // SIGTERM has arrived.
                                if rupu_providers::credential_writes::terminating() {
                                    return Err(terminated(
                                        &mut writer,
                                        &opts.id.run_id,
                                        total_in + total_out,
                                        started,
                                    ));
                                }
                                if compact_context(
                                    messages,
                                    opts,
                                    &run_id_clone,
                                    compaction_seq + 1,
                                    &mut writer,
                                    calibration,
                                )
                                .await
                                {
                                    // Numbered only once it ran: no gaps.
                                    compaction_seq += 1;
                                    compacted_this_turn = true;
                                    req.messages = messages.clone();
                                    continue;
                                }
                            }
                            // Last resort: the delete-oldest trim loop (no max
                            // parsed, compaction failed, or still overflowing).
                            if trim_attempts <= 64 && trim_oldest_exchange(&mut req.messages) > 0 {
                                trim_attempts += 1;
                                writer.write(&Event::Notice {
                                    kind: "context_trim".into(),
                                    message: format!(
                                        "context trimmed to fit window; retrying (attempt {trim_attempts})"
                                    ),
                                })?;
                                writer.flush()?;
                                tracing::warn!(
                                    "context overflow – trimmed messages, attempt {trim_attempts}"
                                );
                                continue;
                            }
                            // Cannot trim further: the ladder, then the
                            // context-overflow failure.
                            closing = Some((
                                format!("context overflow: {e_str}"),
                                RunError::ContextOverflow { turn: turn_idx }.to_string(),
                            ));
                        }
                        // Transient provider errors (network/decode/SSE/5xx/
                        // rate-limit) are retried with backoff before the step
                        // is failed — a single dropped or malformed response
                        // shouldn't kill the run.
                        if closing.is_none()
                            && is_retryable_provider_error(&e)
                            && http_retries < MAX_HTTP_RETRIES
                        {
                            http_retries += 1;
                            let backoff = retry_backoff(http_retries);
                            writer.write(&Event::Notice {
                                kind: "provider_retry".into(),
                                message: format!(
                                    "transient provider error (retry {http_retries}/{MAX_HTTP_RETRIES}): {e_str}"
                                ),
                            })?;
                            writer.flush()?;
                            tracing::warn!(
                                "transient provider error, retry {http_retries}/{MAX_HTTP_RETRIES}: {e_str}"
                            );
                            tokio::select! {
                                _ = wait_stop(&pause, &active_run_cancel) => break CallOutcome::Paused,
                                _ = tokio::time::sleep(backoff) => {},
                            }
                            continue;
                        }
                        // A Preflight failure never involved a provider
                        // request (e.g. the step's agent file failed to
                        // load) — surface the message verbatim instead of
                        // attributing it to a provider. No outcome, no ladder.
                        if closing.is_none()
                            && matches!(e, rupu_providers::ProviderError::Preflight(_))
                        {
                            writer.write(&Event::RunComplete {
                                run_id: opts.id.run_id.clone(),
                                status: RunStatus::Error,
                                total_tokens: total_in + total_out,
                                duration_ms: started.elapsed().as_millis() as u64,
                                error: Some(e_str.clone()),
                                outcome: None,
                            })?;
                            writer.flush()?;
                            return Err(RunError::Preflight(e_str));
                        }
                        // SIGTERM: the process is exiting. No outcome, no
                        // ladder, no hop — the run closes as aborted.
                        if matches!(e, rupu_providers::ProviderError::Terminating)
                            || rupu_providers::credential_writes::terminating()
                        {
                            return Err(terminated(
                                &mut writer,
                                &opts.id.run_id,
                                total_in + total_out,
                                started,
                            ));
                        }
                        // The overflow pipeline above recognised this error
                        // (by class or by its text): it is a context overflow
                        // whatever the provider's own error class says.
                        let overflowed = closing.is_some();
                        let (closing_error, message) = closing.unwrap_or_else(|| {
                            (
                                format!(
                                    "provider: {e_str}{}",
                                    if http_retries > 0 {
                                        format!(" (after {http_retries} retries)")
                                    } else {
                                        String::new()
                                    }
                                ),
                                RunError::Provider(e_str.clone()).to_string(),
                            )
                        });
                        // The error is an outcome; it climbs the ladder
                        // (spec 2026-10-01 §5.2) once the pipeline above
                        // has given up on it.
                        let mut o = if overflowed {
                            crate::outcome::classify_error_as(
                                &e,
                                rupu_providers::reply_error::ErrorClass::ContextOverflow,
                            )
                        } else {
                            crate::outcome::classify_error(&e)
                        };
                        o.id = recovery.next_outcome_id();
                        writer.write(&Event::Outcome {
                            turn_idx,
                            outcome: o.record(),
                        })?;
                        writer.flush()?;
                        let p = crate::recovery::policy(&o.class, false);
                        let hopped = fall_back(
                            &mut writer,
                            opts,
                            messages,
                            &mut recovery,
                            &o,
                            &p,
                            &mut compaction_seq,
                            &mut compacted_this_turn,
                            last_turn_input_tokens,
                            &origin_pins,
                        )
                        .await?;
                        if let FallBack::Terminated = hopped {
                            return Err(terminated(
                                &mut writer,
                                &opts.id.run_id,
                                total_in + total_out,
                                started,
                            ));
                        }
                        if let FallBack::Hopped { messages_changed } = hopped {
                            // Retry the same request on the hop: its model,
                            // output cap and model pins, and every
                            // once-per-turn guard reset for the new client.
                            req.model = opts.model.clone();
                            req.max_tokens = opts.limits.output.tokens;
                            req.context_window = opts.pins.context_window;
                            req.anthropic_speed = opts.pins.anthropic_speed;
                            req.anthropic_task_budget = opts.pins.anthropic_task_budget;
                            req.anthropic_context_management =
                                opts.pins.anthropic_context_management;
                            req.openai_cyber_access = opts.pins.openai_cyber;
                            if messages_changed {
                                req.messages = messages.clone();
                            }
                            http_retries = 0;
                            overflow_compacted = false;
                            output_cap_lowered = false;
                            trim_attempts = 0;
                            long_context_fallback = false;
                            fallback_refusal_noted = false;
                            chain_turn = None;
                            continue;
                        }
                        return Err(provider_exhausted(
                            &mut writer,
                            opts,
                            &o,
                            closing_error,
                            message,
                            total_in + total_out,
                            started,
                        ));
                    }
                }
            };
            // A pause during the provider call stops the run at this safe
            // boundary. The partial response is dropped: no assistant message
            // was committed for this turn, so the transcript ends at the last
            // complete message and is ready to seed a resume.
            let resp: LlmResponse = match call_outcome {
                CallOutcome::Response(r) => *r,
                CallOutcome::Paused => break 'turns LoopOutcome::Paused,
            };
            // The call saw every delivered message: the collectors write
            // their own deliveries' receipts, and the bus the rest (what the
            // run this one continues delivered).
            let pending = injections.pending_seen.take();
            let carried: Vec<String> = std::mem::take(&mut opts.unseen_messages)
                .into_iter()
                .filter(|id| {
                    pending
                        .as_ref()
                        .is_none_or(|(_, _, ids)| !ids.contains(id))
                })
                .collect();
            if let (false, Some(bus)) = (
                carried.is_empty(),
                opts.tool_context.services.message_space.clone(),
            ) {
                let turn = turn_idx;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = bus.mark_seen(&carried, &bus.participant, turn) {
                        tracing::warn!(error = %e, "could not write message receipts");
                    }
                })
                .await;
            }
            if let Some((pipeline, delivered, ids)) = pending {
                let turn = turn_idx;
                let _ = tokio::task::spawn_blocking(move || {
                    let refs: Vec<&crate::collector::Delivered> = delivered.iter().collect();
                    pipeline.seen(&refs, &ids, turn);
                })
                .await;
            }
            // I-48: reasoning tokens (Gemini's thoughtsTokenCount, reported
            // outside candidatesTokenCount) are real, billed tokens. Folding
            // them into the output figure here — where run totals and the
            // persisted per-turn `Usage`/`TurnEnd` events are built — keeps
            // every consumer of those totals (cost calc, context-budget
            // arithmetic, transcript display) honest without a schema
            // change. `resp.usage.reasoning_tokens` itself stays separately
            // readable on `LlmResponse` for anyone inspecting the raw
            // provider response.
            let billable_output_tokens =
                resp.usage.output_tokens as u64 + resp.usage.reasoning_tokens as u64;
            total_in += resp.usage.input_tokens as u64;
            total_out += billable_output_tokens;
            // The call is billed whether or not the transcript write below
            // succeeds: report it to the usage hook (the run's ledger) FIRST,
            // so a failed write can't drop its row.
            let served_model = served_model_of(&opts.model, &resp.model);
            if let Some(cb) = &opts.hooks.on_usage {
                cb(&UsageTurn {
                    kind: UsageKind::Turn,
                    provider: opts.provider_name.clone(),
                    model: opts.model.clone(),
                    input_tokens: resp.usage.input_tokens as u64,
                    output_tokens: billable_output_tokens,
                    cached_tokens: resp.usage.cached_tokens as u64,
                    cache_write_tokens: resp.usage.cache_write_tokens as u64,
                    cache_write_long_tokens: resp.usage.cache_write_long_tokens as u64,
                    cache_write_unreported: resp.usage.cache_write_unreported,
                    served_model: served_model.clone(),
                });
            }
            writer.write(&Event::Usage {
                provider: opts.provider_name.clone(),
                model: opts.model.clone(), // requested model (meaningful attribution; priced)
                served_model,
                input_tokens: resp.usage.input_tokens,
                output_tokens: billable_output_tokens as u32,
                cached_tokens: resp.usage.cached_tokens,
                cache_write_tokens: resp.usage.cache_write_tokens,
                cache_write_long_tokens: resp.usage.cache_write_long_tokens,
                cache_write_unreported: resp.usage.cache_write_unreported,
                purpose: None,
            })?;
            total_cached += resp.usage.cached_tokens as u64;
            last_turn_input_tokens = resp.usage.input_tokens;

            // A server-side fallback served this turn (spec 2026-10-01
            // §4.6): the requested model refused, and the reply is the
            // fallback model's answer. The refusal is recorded as an error
            // outcome with its rung-1 recovery; the turn proceeds normally.
            if let Some(served) = resp.stop.served_by.as_ref() {
                let refused = crate::outcome::Outcome {
                    id: recovery.next_outcome_id(),
                    class: OutcomeClass::Refusal,
                    title: format!("refused · served by {}", served.model),
                    detail: None,
                    wire: serde_json::to_value(&resp.stop.wire).unwrap_or(serde_json::Value::Null),
                    truncated_tool: false,
                };
                writer.write(&Event::Outcome {
                    turn_idx,
                    outcome: refused.record(),
                })?;
                RecoveryEvent {
                    outcome_id: &refused.id,
                    rung: 1,
                    provider: Some(opts.provider_name.clone()),
                    model: Some(served.model.clone()),
                    ..Default::default()
                }
                .write(&mut writer, RecoveryAction::ServedByFallback)?;
            }

            // Classify the reply (spec 2026-10-01 §5.1). A normal reply has
            // no outcome; anything else is recorded ahead of the turn's
            // content.
            let outcome = match crate::outcome::classify_response(&resp) {
                Some(mut o) => {
                    o.id = recovery.next_outcome_id();
                    writer.write(&Event::Outcome {
                        turn_idx,
                        outcome: o.record(),
                    })?;
                    Some(o)
                }
                None => None,
            };
            let policy = outcome
                .as_ref()
                .map(|o| crate::recovery::policy(&o.class, o.truncated_tool));
            // A refused, blocked or retried turn's content never joins the
            // conversation (spec §5.4).
            let discard = policy.is_some_and(|p| p.discard_partial);
            // An empty reply is never sent back either: providers reject an
            // empty assistant message.
            let empty_reply = outcome
                .as_ref()
                .is_some_and(|o| o.class == OutcomeClass::EmptyReply);

            // Proactive context compaction: if the previous turn's input exceeded
            // the configured threshold, summarise older turns before building the
            // next request. Must run after usage accounting.
            if let Some(threshold) = opts.limits.compact_threshold() {
                if resp.usage.input_tokens as u64 > threshold {
                    // The summariser is an LLM call too: none once SIGTERM
                    // has arrived. The turn the model already answered is
                    // not dropped: its content lands before the abort, as
                    // it does when the abort happens at the tool dispatch.
                    if rupu_providers::credential_writes::terminating() {
                        if !discard {
                            emit_turn_content(&mut writer, &resp.content)?;
                        }
                        return Err(terminated(
                            &mut writer,
                            &opts.id.run_id,
                            total_in + total_out,
                            started,
                        ));
                    }
                    let run_id_clone = opts.id.run_id.clone();
                    let last_input_tokens = resp.usage.input_tokens;
                    if compact_context(
                        messages,
                        opts,
                        &run_id_clone,
                        compaction_seq + 1,
                        &mut writer,
                        last_input_tokens,
                    )
                    .await
                    {
                        // Numbered only once it ran: no gaps.
                        compaction_seq += 1;
                        compacted_this_turn = true;
                    }
                }
            }

            // A discarded turn: its content is not emitted, not dispatched
            // and not kept. Rung 0 can retry it (with the output cap raised,
            // or once for an incomplete reply); otherwise it climbs the ladder.
            if let (true, Some(o), Some(p)) = (discard, outcome.as_ref(), policy) {
                emit_discarded_blocks(&mut writer, &resp.content, opts.stream.no_stream)?;
                writer.write(&turn_end_event(
                    turn_idx,
                    &resp,
                    billable_output_tokens,
                    true,
                ))?;
                writer.flush()?;
                // The cap this turn was sent with was lowered (model-limits
                // §7) below what the model can produce.
                let cap_was_lowered = output_cap_lowered
                    && matches!(
                        (opts.limits.output.tokens, req.max_tokens),
                        (Some(full), Some(sent)) if full > sent
                    );
                let retry = match p.rung0 {
                    Rung0::RetryRaisedCap => cap_was_lowered,
                    Rung0::RetryTurn => true,
                    _ => false,
                };
                if retry {
                    let chain = *chain_turn.get_or_insert(turn_idx);
                    if let Rung0Step::Act(attempt) = rung0_step(&mut recovery, chain, &p) {
                        let raise_cap = p.rung0 == Rung0::RetryRaisedCap;
                        // The cap was lowered because input + max_tokens
                        // overflowed the window: the same input at the full
                        // cap fails the same way, so the history is compacted
                        // first. When nothing can be compacted, the ladder.
                        let compacted = if !raise_cap || compacted_this_turn {
                            compacted_this_turn
                        } else {
                            // The summariser is an LLM call too: none once
                            // SIGTERM has arrived.
                            if rupu_providers::credential_writes::terminating() {
                                return Err(terminated(
                                    &mut writer,
                                    &opts.id.run_id,
                                    total_in + total_out,
                                    started,
                                ));
                            }
                            let run_id_clone = opts.id.run_id.clone();
                            let ran = compact_context(
                                messages,
                                opts,
                                &run_id_clone,
                                compaction_seq + 1,
                                &mut writer,
                                last_turn_input_tokens.max(1),
                            )
                            .await;
                            if ran {
                                compaction_seq += 1;
                            }
                            ran
                        };
                        if !raise_cap || compacted {
                            let step = || RecoveryEvent {
                                outcome_id: &o.id,
                                attempt: Some(attempt),
                                budget: Some(p.budget),
                                ..Default::default()
                            };
                            if raise_cap {
                                step().write(&mut writer, RecoveryAction::Compacted)?;
                            }
                            RecoveryEvent {
                                reason: raise_cap.then(|| {
                                    "output cap raised to the model maximum after compaction"
                                        .to_string()
                                }),
                                ..step()
                            }
                            .write(&mut writer, RecoveryAction::Retried)?;
                            writer.flush()?;
                            // The next turn is built from `opts.limits`
                            // again: the full output cap, on `messages` as
                            // they now stand.
                            turn_idx += 1;
                            if is_stopping(&pause, &active_run_cancel) {
                                break 'turns LoopOutcome::Paused;
                            }
                            continue 'turns;
                        }
                    }
                }
                // Rungs 1–2: retry the turn on a fallback.
                match fall_back(
                    &mut writer,
                    opts,
                    messages,
                    &mut recovery,
                    o,
                    &p,
                    &mut compaction_seq,
                    &mut compacted_this_turn,
                    last_turn_input_tokens,
                    &origin_pins,
                )
                .await?
                {
                    FallBack::Hopped { .. } => {
                        turn_idx += 1;
                        chain_turn = None;
                        if is_stopping(&pause, &active_run_cancel) {
                            break 'turns LoopOutcome::Paused;
                        }
                        continue 'turns;
                    }
                    FallBack::Terminated => {
                        return Err(terminated(
                            &mut writer,
                            &opts.id.run_id,
                            total_in + total_out,
                            started,
                        ));
                    }
                    FallBack::Exhausted => {}
                }
                break 'turns exhausted(&mut writer, opts, o, &mut turn_idx)?;
            }

            // Emit the turn's content blocks in the provider's own order —
            // thinking, text, and tool_use land in the transcript exactly as
            // the model produced them (spec §3 emission-order contract).
            let tool_uses = emit_turn_content(&mut writer, &resp.content)?;
            // Publish canonical calls before permission or execution can await.
            // Otherwise small turns remain in the JSONL buffer for the entire
            // command, leaving reconnecting readers blind to active work. A
            // write failure still aborts before any tool is dispatched.
            if !tool_uses.is_empty() {
                writer.flush()?;
            }

            // Dispatch tool calls in order.
            let mut tool_results: Vec<(String, String, Option<String>)> = Vec::new();
            for (call_sequence, (call_id, tool_name, input)) in tool_uses.into_iter().enumerate() {
                if is_paused(&active_run_cancel) {
                    // Every ToolUse already emitted above still gets a paired
                    // result, even when Stop prevents its invocation entirely.
                    let out = tool_stop::ToolStop::NotStarted.output();
                    writer.write(&Event::ToolResult {
                        call_id: call_id.clone(), output: out.stdout.clone(),
                        error: out.error.clone(), duration_ms: 0, structured: out.structured,
                    })?;
                    let bound = registry.get(&tool_name);
                    writer.write(&tool_audit(&grant, &tool_name,
                        bound.as_ref().map(|tool| tool.name()),
                        "not_dispatched:cancelled".into()))?;
                    tool_results.push((call_id, out.stdout, out.error));
                    continue;
                }
                // Resolve the name the model used (canonical or a legacy
                // alias) to the tool and its descriptor. The transcript's
                // `ToolCall` keeps the name the model actually used.
                let tool = match registry.get(&tool_name) {
                    Some(t) => t,
                    None => {
                        // Not in the grant: a genuinely unknown name, or a
                        // tool the run doesn't offer (narrowed by `actions:`,
                        // never granted, or unavailable). A DENIAL: feed the
                        // model a tool error so it can adapt, WITHOUT failing
                        // the run, and audit it as `not_granted`.
                        let err = format!("unknown tool: {tool_name}");
                        writer.write(&Event::ToolResult {
                            call_id: call_id.clone(),
                            output: String::new(),
                            error: Some(err.clone()),
                            duration_ms: 0,
                            structured: None,
                        })?;
                        let definition = grant.catalog.resolve_definition(&tool_name, opts.alias_scope);
                        let canonical = definition.as_ref().map(|d| d.name.as_str());
                        writer.write(&tool_audit(
                            &grant,
                            &tool_name,
                            canonical,
                            "not_granted".into(),
                        ))?;
                        if let Some(cb) = opts.hooks.on_tool_call.as_ref() {
                            writer.flush()?;
                            cb(opts.step(), &tool_name, true);
                        }
                        tool_results.push((call_id, String::new(), Some(err)));
                        continue;
                    }
                };
                let descriptor = tool.descriptor();

                // Permission: a pure function of the tool's effect and the
                // run's mode (W1). The operator is asked only for a
                // write/external call under `ask` with a prompter.
                let mut spawn_ceiling = None;
                let mut approval_permit: Option<Box<dyn rupu_tools::approval::ApprovalPermit>> = None;
                let mut approval_record: Option<rupu_transcript::ToolApprovalRecord> = None;
                let decision = if opts.permission.mode() == PermissionMode::Ask
                    && matches!(descriptor.effect, rupu_tools::Effect::Write | rupu_tools::Effect::External)
                    && opts.permission.authorizer().is_some()
                {
                    let authorizer = opts.permission.authorizer().expect("checked above");
                    let request = approval_request(authorizer.as_ref(), &opts.tool_context, &grant,
                        descriptor, &input, &call_id, &tool_name, turn_idx, call_sequence as u64)?;
                    let mut observe = |value| {
                        let record: rupu_transcript::ToolApprovalRecord = serde_json::from_value(value)
                            .map_err(|_| rupu_tools::approval::ApprovalError("invalid broker event".into()))?;
                        writer.write(&Event::ToolApproval { record: record.clone() })
                            .and_then(|_| writer.flush())
                            .map_err(|_| rupu_tools::approval::ApprovalError("approval transcript unavailable".into()))?;
                        approval_record = Some(record);
                        Ok(())
                    };
                    let outcome = tokio::select! {
                        biased;
                        _ = wait_stop(&pause, &active_run_cancel) => None,
                        result = authorizer.authorize(request, &mut observe) => Some(result),
                    };
                    let outcome = match outcome {
                        Some(result) => result.map_err(|e| RunError::Approval(e.to_string()))?,
                        None if is_paused(&active_run_cancel) => {
                            let out = tool_stop::ToolStop::NotStarted.output();
                            writer.write(&Event::ToolResult { call_id: call_id.clone(),
                                output: out.stdout.clone(), error: out.error.clone(),
                                duration_ms: 0, structured: out.structured })?;
                            writer.write(&tool_audit(&grant, &tool_name,
                                Some(descriptor.name.as_str()), "not_dispatched:cancelled".into()))?;
                            tool_results.push((call_id, out.stdout, out.error));
                            continue;
                        }
                        None => return Err(RunError::Approval("approval cancelled with run".into())),
                    };
                    match outcome {
                        rupu_tools::approval::ApprovalOutcome::Denied { .. } => Decision::Deny { reason: DenyReason::OperatorDenied },
                        rupu_tools::approval::ApprovalOutcome::Permitted(permit) => {
                            if let Some(record) = &mut approval_record {
                                record.state = "dispatch_reserved".into();
                                writer.write(&Event::ToolApproval { record: record.clone() })?;
                                writer.flush()?;
                            }
                            approval_permit = Some(permit);
                            Decision::Allow
                        }
                    }
                } else {
                    opts.permission.decide_call(&descriptor.name, descriptor.effect, &input, &mut allow_always)
                };
                match decision {
                    Decision::Allow => {}
                    Decision::AllowDegraded => {
                        if !degraded_noticed {
                            degraded_noticed = true;
                            writer.write(&Event::Notice {
                                kind: rupu_tools::permission::DEGRADED_NOTICE_KIND.into(),
                                message: rupu_tools::permission::DEGRADED_NOTICE_MESSAGE.into(),
                            })?;
                        }
                    }
                    Decision::Spawn { ceiling } => spawn_ceiling = Some(ceiling),
                    Decision::Deny { reason } => {
                        writer.write(&Event::ToolResult {
                            call_id: call_id.clone(),
                            output: String::new(),
                            error: Some("permission_denied".into()),
                            duration_ms: 0,
                            structured: None,
                        })?;
                        writer.write(&tool_audit(
                            &grant,
                            &tool_name,
                            Some(descriptor.name.as_str()),
                            denied(reason),
                        ))?;
                        tool_results.push((
                            call_id,
                            String::new(),
                            Some("permission_denied".into()),
                        ));
                        if let Some(cb) = opts.hooks.on_tool_call.as_ref() {
                            writer.flush()?;
                            cb(opts.step(), &tool_name, true);
                        }
                        continue;
                    }
                    Decision::Stop => {
                        writer.write(&tool_audit(
                            &grant,
                            &tool_name,
                            Some(descriptor.name.as_str()),
                            "denied:operator_stop".into(),
                        ))?;
                        writer.write(&Event::RunComplete {
                            run_id: opts.id.run_id.clone(),
                            status: RunStatus::Aborted,
                            total_tokens: total_in + total_out,
                            duration_ms: started.elapsed().as_millis() as u64,
                            error: Some("operator_stop".into()),
                            outcome: None,
                        })?;
                        writer.flush()?;
                        return Err(RunError::OperatorStop { turn: turn_idx });
                    }
                }

                // The audit callback fires AFTER `invoke` resolves: a policy
                // denial above already reported `blocked: true`, and a tool
                // may still refuse inside `invoke` (`ToolError::
                // PermissionDenied`), so `blocked` is derived from the actual
                // outcome below (spec §4a/§4b; a denial MUST show `blocked:
                // true`). Exactly one callback invocation per call.
                // Both select arms may be ready when a permit arrives.
                // Recheck immediately before dispatch; dropping a reserved
                // permit closes the channel and preserves unknown evidence.
                if approval_permit.is_some() && is_paused(&pause) && !is_paused(&active_run_cancel) {
                    return Err(RunError::Approval("approved call cancelled before dispatch".into()));
                }
                // No new tool dispatch once SIGTERM has arrived.
                if rupu_providers::credential_writes::terminating() {
                    return Err(terminated(
                        &mut writer,
                        &opts.id.run_id,
                        total_in + total_out,
                        started,
                    ));
                }
                let started_tool = Instant::now();
                // Per-invocation context: stamp THIS call's id so the bash
                // tool can attribute captured connections to it. Cloned
                // (cheap: Arcs + small fields) so a sibling call in the
                // same turn never inherits a stale id.
                let mut call_ctx = opts.tool_context.clone();
                call_ctx.call = rupu_tools::CallContext {
                    turn_index: Some(turn_idx),
                    call_sequence: Some(call_sequence as u64),
                    tool_call_id: Some(call_id.clone()),
                    spawn_ceiling,
                    called_as: Some(tool_name.clone()),
                };
                let (invoke_result, interrupted) = tool_stop::invoke(
                    tool.as_ref(), input.clone(), &call_ctx, &active_run_cancel,
                ).await;
                if let Some(permit) = approval_permit.take() {
                    let success = invoke_result.as_ref().is_ok_and(|out| out.error.is_none());
                    let outcome = rupu_tools::approval::ApprovalCompletion {
                        success,
                        error: (!success).then(|| if let Some(stop) = interrupted {
                            stop.error_code().into()
                        } else { "tool_returned_error".into() }),
                        result_fingerprint: None,
                    };
                    if permit.complete(outcome).await.is_err() {
                        // A handler already ran. Preserve its observed result,
                        // stop this run, and never retry a side effect because
                        // its approval receipt could not be confirmed.
                        let (output, error, structured) = match &invoke_result {
                            Ok(out) => (clamp_tool_result_text(&out.stdout), out.error.clone(), out.structured.clone()),
                            Err(_) => (String::new(), Some("tool_returned_error".into()), None),
                        };
                        writer.write(&Event::ToolResult { call_id: call_id.clone(), output, error,
                            duration_ms: started_tool.elapsed().as_millis() as u64, structured })?;
                        if let Some(record) = &mut approval_record { record.state = "unknown".into(); writer.write(&Event::ToolApproval { record: record.clone() })?; }
                        writer.flush()?;
                        return Err(RunError::Approval("outcome receipt unconfirmed; inspect the run before any new attempt".into()));
                    }
                    if let Some(record) = &mut approval_record { record.state = if interrupted.is_some() { "unknown" } else { "completed" }.into(); writer.write(&Event::ToolApproval { record: record.clone() })?; }
                }
                let blocked = matches!(invoke_result, Err(rupu_tools::ToolError::PermissionDenied));
                match invoke_result {
                    Ok(out) => {
                        let clamped_stdout = clamp_tool_result_text(&out.stdout);
                        writer.write(&Event::ToolResult {
                            call_id: call_id.clone(),
                            output: clamped_stdout.clone(),
                            error: out.error.clone(),
                            duration_ms: started_tool.elapsed().as_millis() as u64,
                            structured: out.structured.clone(),
                        })?;
                        if descriptor.name == rupu_tools::skills::LOAD.name && out.error.is_none() {
                            if let Some(s) = out.structured.as_ref() {
                                record_skill_load(
                                    &mut writer,
                                    &grant,
                                    &mut opts.loaded_skills,
                                    s,
                                )?;
                            }
                        }
                        if let Some(d) = out.derived.clone() {
                            match d {
                                DerivedEvent::FileEdit { path, kind, diff } => {
                                    writer.write(&Event::FileEdit {
                                        path,
                                        kind: parse_file_edit_kind(&kind),
                                        diff,
                                    })?;
                                }
                                DerivedEvent::CommandRun {
                                    argv,
                                    cwd,
                                    exit_code,
                                    stdout_bytes,
                                    stderr_bytes,
                                } => {
                                    writer.write(&Event::CommandRun {
                                        argv,
                                        cwd,
                                        exit_code,
                                        stdout_bytes,
                                        stderr_bytes,
                                    })?;
                                }
                                DerivedEvent::MessageSent {
                                    reply_to,
                                    id,
                                    from,
                                    from_codename,
                                    to,
                                    kind,
                                    post_kind,
                                    body,
                                    delivery,
                                } => {
                                    writer.write(&Event::Message {
                                        reply_to,
                                        id,
                                        direction: rupu_transcript::MessageDirection::Sent,
                                        from,
                                        from_codename,
                                        to,
                                        kind,
                                        body,
                                        urgent: false,
                                        via: rupu_transcript::MessageVia::Tool,
                                        post_kind,
                                        delivery: Some(delivery),
                                    })?;
                                }
                                DerivedEvent::Notice { kind, message } => {
                                    writer.write(&Event::Notice { kind, message })?;
                                }
                            }
                        }
                        tool_results.push((call_id, clamped_stdout, out.error));
                    }
                    Err(e) => {
                        let msg = format!("{e}");
                        writer.write(&Event::ToolResult {
                            call_id: call_id.clone(),
                            output: String::new(),
                            error: Some(msg.clone()),
                            duration_ms: started_tool.elapsed().as_millis() as u64,
                            structured: None,
                        })?;
                        tool_results.push((call_id, String::new(), Some(msg)));
                    }
                }
                // A tool may still refuse inside `invoke` (the MCP adapter's
                // own gate): that is a denial too.
                let decision = if let Some(stop) = interrupted {
                    stop.audit_decision().to_string()
                } else if blocked {
                    "denied:tool".to_string()
                } else {
                    DECISION_ALLOWED.to_string()
                };
                writer.write(&tool_audit(
                    &grant,
                    &tool_name,
                    Some(descriptor.name.as_str()),
                    decision,
                ))?;
                if let Some(cb) = opts.hooks.on_tool_call.as_ref() {
                    // Flush first so a concurrently-appending side writer
                    // (the orchestrator's tool_audit closure) that fires
                    // from `cb` reliably lands AFTER this call's
                    // `ToolResult` event in on-disk order.
                    writer.flush()?;
                    cb(opts.step(), &tool_name, blocked);
                }
            }

            writer.write(&turn_end_event(
                turn_idx,
                &resp,
                billable_output_tokens,
                empty_reply,
            ))?;
            writer.flush()?;

            // Append assistant + tool_result(s) to messages so the next
            // turn sees them. `Message::assistant` only takes &str, so we
            // construct a multi-block assistant message manually. A reply
            // with no content is not appended (replay folds none either);
            // after a `pause_turn` the content joins the paused message.
            // Blocks abandoned at a mid-output server-side fallback are left
            // out ([`conversation_content`]), as replay leaves them out.
            if !empty_reply {
                let kept = conversation_content(&resp.content);
                if !kept.is_empty() {
                    match messages.last_mut() {
                        Some(last) if merge_next_assistant && last.role == Role::Assistant => {
                            last.content.extend(kept);
                        }
                        _ => messages.push(Message {
                            role: Role::Assistant,
                            content: kept,
                        }),
                    }
                }
                merge_next_assistant = false;
            }
            // Whether the model requested any tool calls this turn. This — not
            // `stop_reason` — is the real "should I continue?" signal: tool
            // calls produce tool_results that we append below as a user
            // message, so the next request ends with a user turn.
            let made_tool_calls = !tool_results.is_empty();
            if !tool_results.is_empty() {
                let mut blocks: Vec<ContentBlock> = Vec::new();
                for (call_id, output, error) in tool_results {
                    let is_error = error.is_some();
                    let content = if let Some(e) = error {
                        clamp_tool_result_text(&format!("error: {e}\n{output}"))
                    } else {
                        output
                    };
                    blocks.push(ContentBlock::ToolResult {
                        tool_use_id: call_id,
                        content,
                        is_error,
                    });
                }
                messages.push(Message {
                    role: Role::User,
                    content: blocks,
                });
            }

            // A session Stop must persist the paired results above, then end
            // before recovery or compaction can issue another provider request.
            if is_paused(&active_run_cancel) {
                turn_idx += 1;
                break 'turns LoopOutcome::Paused;
            }

            // Rung 0 for a kept turn (spec 2026-10-01 §5.2). A warning outcome
            // (an unrecognized or unreported stop) gets no recovery: the
            // content rule below decides. Every other outcome either
            // continues the run here or ends it at the ladder; none reaches
            // the success rule without tool calls.
            if let (Some(o), Some(p)) = (outcome.as_ref(), policy) {
                if o.severity() != Severity::Warning {
                    let chain = *chain_turn.get_or_insert(turn_idx);
                    let step = match p.rung0 {
                        Rung0::ContinuePause
                        | Rung0::ContinueTruncated
                        | Rung0::CompactThenContinue
                        | Rung0::CorrectMalformed
                        | Rung0::NudgeEmpty => rung0_step(&mut recovery, chain, &p),
                        _ => Rung0Step::OverBudget,
                    };
                    let over_budget = matches!(step, Rung0Step::OverBudget);
                    let attempt = match step {
                        Rung0Step::Act(attempt) => attempt,
                        Rung0Step::OverBudget | Rung0Step::Capped => {
                            // Still paused after every continuation: the
                            // reply is incomplete. Its partial is already in
                            // the conversation, so it is not discarded; it
                            // climbs the ladder as `Incomplete`, under
                            // `Incomplete`'s policy.
                            let incomplete = (over_budget && p.rung0 == Rung0::ContinuePause)
                                .then(|| still_paused(&mut recovery, o, p.budget));
                            if let Some(incomplete) = incomplete.as_ref() {
                                writer.write(&Event::Outcome {
                                    turn_idx,
                                    outcome: incomplete.record(),
                                })?;
                            }
                            let (o, p) = match incomplete.as_ref() {
                                Some(i) => (i, crate::recovery::policy(&i.class, false)),
                                None => (o, p),
                            };
                            // Rungs 1–2: retry on a fallback. The `Capped`
                            // case takes no hop: every hop costs an action.
                            match fall_back(
                                &mut writer,
                                opts,
                                messages,
                                &mut recovery,
                                o,
                                &p,
                                &mut compaction_seq,
                                &mut compacted_this_turn,
                                last_turn_input_tokens,
                                &origin_pins,
                            )
                            .await?
                            {
                                FallBack::Hopped { .. } => {
                                    turn_idx += 1;
                                    chain_turn = None;
                                    if is_stopping(&pause, &active_run_cancel) {
                                        break 'turns LoopOutcome::Paused;
                                    }
                                    continue 'turns;
                                }
                                FallBack::Terminated => {
                                    return Err(terminated(
                                        &mut writer,
                                        &opts.id.run_id,
                                        total_in + total_out,
                                        started,
                                    ));
                                }
                                FallBack::Exhausted => {}
                            }
                            break 'turns exhausted(&mut writer, opts, o, &mut turn_idx)?;
                        }
                    };
                    let continued = |reason: Option<&str>| RecoveryEvent {
                        outcome_id: &o.id,
                        attempt: Some(attempt),
                        budget: Some(p.budget),
                        reason: reason.map(str::to_string),
                        ..Default::default()
                    };
                    // The tool calls this turn made already continue the run
                    // (their results end the conversation on a user turn).
                    let tool_calls_ran = Some("tool calls ran");
                    let note: Option<String> = match p.rung0 {
                        Rung0::ContinuePause if made_tool_calls => {
                            continued(tool_calls_ran)
                                .write(&mut writer, RecoveryAction::Continued)?;
                            None
                        }
                        Rung0::ContinuePause => {
                            // Re-send with the paused content last and no new
                            // user message; the continuation joins it.
                            RecoveryEvent {
                                merge_into_previous: true,
                                continues_output: true,
                                ..continued(None)
                            }
                            .write(&mut writer, RecoveryAction::Continued)?;
                            writer.flush()?;
                            merge_next_assistant = true;
                            turn_idx += 1;
                            continue 'turns;
                        }
                        Rung0::ContinueTruncated | Rung0::CompactThenContinue => {
                            if p.rung0 == Rung0::CompactThenContinue {
                                // A compaction that already ran this turn
                                // (the proactive one) is not repeated on the
                                // history it just produced.
                                let compacted = if compacted_this_turn {
                                    true
                                } else {
                                    // The summariser is an LLM call too: none
                                    // once SIGTERM has arrived.
                                    if rupu_providers::credential_writes::terminating() {
                                        return Err(terminated(
                                            &mut writer,
                                            &opts.id.run_id,
                                            total_in + total_out,
                                            started,
                                        ));
                                    }
                                    let run_id_clone = opts.id.run_id.clone();
                                    let ran = compact_context(
                                        messages,
                                        opts,
                                        &run_id_clone,
                                        compaction_seq + 1,
                                        &mut writer,
                                        last_turn_input_tokens.max(1),
                                    )
                                    .await;
                                    if ran {
                                        compaction_seq += 1;
                                    }
                                    ran
                                };
                                if compacted {
                                    continued(None)
                                        .write(&mut writer, RecoveryAction::Compacted)?;
                                }
                            }
                            if made_tool_calls {
                                continued(tool_calls_ran)
                                    .write(&mut writer, RecoveryAction::Continued)?;
                                None
                            } else {
                                RecoveryEvent {
                                    continues_output: true,
                                    ..continued(None)
                                }
                                .write(&mut writer, RecoveryAction::Continued)?;
                                Some(crate::recovery::TRUNCATION_NOTE.to_string())
                            }
                        }
                        Rung0::CorrectMalformed => {
                            continued(None).write(&mut writer, RecoveryAction::Continued)?;
                            Some(malformed_correction(&resp.stop))
                        }
                        Rung0::NudgeEmpty => {
                            continued(None).write(&mut writer, RecoveryAction::Continued)?;
                            Some(crate::recovery::EMPTY_REPLY_NOTE.to_string())
                        }
                        // `rung0_step` above only acts on the rows handled
                        // here; anything else already went to the ladder.
                        _ => break 'turns exhausted(&mut writer, opts, o, &mut turn_idx)?,
                    };
                    if let Some(note) = note {
                        // The note is a user turn: it joins tool results (or a
                        // trailing user turn) the way replay folds it.
                        push_user_turn(messages, &note);
                        writer.write(&Event::UserMessage { content: note })?;
                        writer.flush()?;
                        turn_idx += 1;
                        if is_stopping(&pause, &active_run_cancel) {
                            break 'turns LoopOutcome::Paused;
                        }
                        continue 'turns;
                    }
                    writer.flush()?;
                }
            }

            turn_idx += 1;
            // Continue only when the model requested tools (we appended their
            // results as a user message, so the next request ends with a user
            // turn). With no tool calls the assistant's message is the final
            // answer — terminate. Continuing would re-send a conversation
            // ending in an assistant message, which models without prefill
            // support reject ("the conversation must end with a user message"),
            // and which is the wrong behaviour in general. `stop_reason` is
            // only a hint: an unrecognized/absent value deserializes to `None`,
            // so it must not be the sole terminator.
            //
            // The success rule (spec §5.3): only a turn with no outcome or a
            // warning one reaches here without tool calls — every error
            // outcome either continued above or ended at the ladder.
            if !made_tool_calls {
                break 'turns LoopOutcome::Status(RunStatus::Ok, None, None);
            }
            // The run moved on through tool calls: the next turn starts a
            // new logical turn with fresh rung-0 budgets.
            chain_turn = None;
            // Cooperative pause after a full tool-calling turn: the tool(s) ran
            // to completion and their results are recorded in both the
            // transcript and `messages` (no dangling tool_call). Stop here,
            // before issuing the next turn's provider request.
            if is_stopping(&pause, &active_run_cancel) {
                break 'turns LoopOutcome::Paused;
            }
        };

        let (result_status, paused, terminal_error, run_outcome) = match loop_outcome {
            LoopOutcome::Status(s, why, outcome) => (s, false, why, outcome),
            LoopOutcome::Paused => (RunStatus::Aborted, true, Some(
                if is_paused(&active_run_cancel) { "cancelled by operator" } else { "paused" }.into()
            ), None),
        };

        writer.write(&Event::RunComplete {
            run_id: opts.id.run_id.clone(),
            status: result_status,
            total_tokens: total_in + total_out,
            duration_ms: started.elapsed().as_millis() as u64,
            // Previously hard-coded to `Some("paused")` / `None`, which left a
            // max-turns bust writing `status: error` with no reason at all.
            error: terminal_error.clone(),
            outcome: run_outcome.clone(),
        })?;
        writer.flush()?;

        Ok(RunResult {
            status: result_status,
            turns: turn_idx.saturating_sub(initial_turn_idx),
            total_tokens_in: total_in,
            total_tokens_out: total_out,
            total_tokens_cached: total_cached,
            final_messages: messages.clone(),
            paused,
            error: terminal_error,
            final_limits: opts.limits.clone(),
            outcome: run_outcome,
            loaded_skills: opts.loaded_skills.clone(),
        })
    }
    .await;

    // -----------------------------------------------------------------------
    // Unconditional coverage-writer teardown — runs on BOTH success and error.
    //
    // Drop the ToolContext's Arc<CoverageWriter> clone BEFORE calling shutdown
    // so the writer task's mpsc channel closes cleanly.  If ToolContext still
    // holds a clone when shutdown() awaits the JoinHandle, the task's recv()
    // never sees EOF and the await hangs indefinitely.
    // -----------------------------------------------------------------------
    opts.tool_context.services.coverage_writer = None;
    // The run leaves its message space (spec F1a §3.1), unless it stays
    // joined between runs (an agentiflow lead's rounds, a session's turns).
    if let Some(bus) = opts.tool_context.services.message_space.clone() {
        if bus.leaves_on_exit() {
            let status = match &inner_result {
                Ok(r) if r.paused => "paused",
                Ok(r) => match r.status {
                    RunStatus::Ok => "done",
                    RunStatus::Error => "failed",
                    RunStatus::Aborted => "aborted",
                },
                Err(_) => "failed",
            };
            if let Err(e) = tokio::task::spawn_blocking(move || bus.leave(status))
                .await
                .unwrap_or(Ok(()))
            {
                tracing::warn!(error = %e, "could not record the run leaving its message space");
            }
        }
    }
    // Release the run's subprocess-capture state once, at run end.
    if let Some(cap) = &opts.tool_context.services.net_capture {
        cap.run_finished(&opts.id.run_id);
    }
    if let Some(h) = coverage_handle {
        h.shutdown().await;
    }

    inner_result
}

/// The run's record of its collectors' injections (spec F1a §6).
#[derive(Default)]
struct InjectionLog {
    /// The every-turn injections of the turn before, by source and content:
    /// one is recorded again only when its content changes.
    every_turn: std::collections::HashSet<(String, String)>,
    /// Messages already recorded as received (a standing directive is
    /// delivered every turn, received once).
    received: std::collections::HashSet<String>,
    /// This turn's newly delivered messages, for their receipts once the
    /// model call has seen them.
    pending_seen: Option<(
        crate::collector::CollectorPipeline,
        Vec<crate::collector::Delivered>,
        Vec<String>,
    )>,
}

/// The messages `transcript` received with no model call after them: their
/// receipts were never written. A missing or unreadable transcript has
/// none.
fn unreceipted_messages(transcript: &std::path::Path) -> Vec<String> {
    let Ok(events) = rupu_transcript::JsonlReader::iter(transcript) else {
        return Vec::new();
    };
    let mut pending = Vec::new();
    for e in events.flatten() {
        match e {
            Event::Message {
                id,
                direction: rupu_transcript::MessageDirection::Received,
                ..
            } => pending.push(id),
            Event::Usage { .. } => pending.clear(),
            _ => {}
        }
    }
    pending
}

/// Record one delivered injection: a `message { received }` per message it
/// carries that the run hasn't recorded yet, then the `injected` event (at
/// the position replay re-inserts a `once` injection).
fn record_injection(
    writer: &mut JsonlWriter,
    d: &crate::collector::Delivered,
    received: &mut std::collections::HashSet<String>,
) -> Result<(), RunError> {
    let inj = &d.injection;
    for m in &inj.messages {
        if !received.insert(m.id.clone()) {
            continue;
        }
        writer.write(&Event::Message {
            reply_to: m.reply_to.clone(),
            id: m.id.clone(),
            direction: rupu_transcript::MessageDirection::Received,
            from: m.from.clone(),
            from_codename: m.from_codename.clone(),
            to: m.to.clone(),
            kind: m.kind.clone(),
            post_kind: m.post_kind.clone(),
            body: m.body.clone(),
            urgent: m.urgent,
            via: rupu_transcript::MessageVia::Injected,
            delivery: None,
        })?;
    }
    writer.write(&Event::Injected {
        source: inj.source.clone(),
        kind: inj.kind.as_str().to_string(),
        cadence: inj.cadence.as_str().to_string(),
        content: inj.content.clone(),
        message_ids: inj.messages.iter().map(|m| m.id.clone()).collect(),
    })?;
    Ok(())
}

/// The transcript's record of a run's permission mode.
fn approval_fingerprint(value: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    fn canonical(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let ordered: std::collections::BTreeMap<_, _> = map.iter().collect();
                serde_json::Value::Object(
                    ordered
                        .into_iter()
                        .map(|(key, value)| (key.clone(), canonical(value)))
                        .collect(),
                )
            }
            serde_json::Value::Array(values) => {
                serde_json::Value::Array(values.iter().map(canonical).collect())
            }
            other => other.clone(),
        }
    }
    format!(
        "sha256:{:x}",
        Sha256::digest(serde_json::to_vec(&canonical(value)).expect("JSON value"))
    )
}

#[allow(clippy::too_many_arguments)]
fn approval_request(
    authorizer: &dyn rupu_tools::approval::CallAuthorizer,
    ctx: &ToolContext,
    grant: &ResolvedGrant,
    descriptor: &rupu_tools::ToolDefinition,
    input: &serde_json::Value,
    call_id: &str,
    called_as: &str,
    turn_index: u32,
    call_sequence: u64,
) -> Result<rupu_tools::approval::CallApprovalRequest, RunError> {
    use rupu_tools::approval::{ApprovalEffect, ApprovalRemote, CallApprovalRequest};
    let mut owner = authorizer.root_owner();
    if owner.workspace_id != ctx.workspace.id
        || owner.workspace_path != ctx.workspace.path.to_string_lossy()
    {
        return Err(RunError::Approval("call workspace changed".into()));
    }
    owner.run_id = ctx.identity.run_id.clone();
    owner.parent_run_id = ctx.identity.parent.as_ref().map(|p| p.run_id.clone());
    owner.root_run_id = ctx
        .identity
        .parent
        .as_ref()
        .map(|p| p.root_run_id.clone())
        .unwrap_or_else(|| ctx.identity.run_id.clone());
    let remote = descriptor.remote_identity().map(|id| ApprovalRemote {
        server_id: id.server.clone(),
        tool: id.tool.clone(),
    });
    let metadata = serde_json::json!({"name": descriptor.name, "effect": descriptor.effect,
        "schema": descriptor.input_schema(), "description": descriptor.description,
        "remote": remote});
    let entries: Vec<_> = grant
        .entries
        .iter()
        .map(|(name, entry)| {
            serde_json::json!({
                "name": name, "effect": entry.descriptor.effect, "reasons": entry.reasons_string(),
                "schema": entry.descriptor.input_schema()
            })
        })
        .collect();
    if serde_json::to_vec(input)
        .map_err(|_| RunError::Approval("invalid tool input".into()))?
        .len()
        > 256 * 1024
    {
        return Err(RunError::Approval("tool input exceeds review bound".into()));
    }
    Ok(CallApprovalRequest {
        owner,
        turn_index: turn_index.into(),
        tool_call_id: call_id.into(),
        call_sequence,
        tool: descriptor.name.clone(),
        called_as: called_as.into(),
        effect: match descriptor.effect {
            rupu_tools::Effect::Write => ApprovalEffect::Write,
            rupu_tools::Effect::External => ApprovalEffect::External,
            _ => {
                return Err(RunError::Approval(
                    "effect does not require approval".into(),
                ))
            }
        },
        descriptor_fingerprint: approval_fingerprint(&metadata),
        grant_fingerprint: approval_fingerprint(&serde_json::json!(entries)),
        remote,
        input: input.clone(),
    })
}

fn run_mode(mode: PermissionMode) -> RunMode {
    match mode {
        PermissionMode::Bypass => RunMode::Bypass,
        PermissionMode::Readonly => RunMode::Readonly,
        PermissionMode::Ask => RunMode::Ask,
    }
}

/// Write the run's `tool_grant` event and one `tool_unavailable` notice per
/// tool it names that the run can't serve (P7).
fn write_tool_grant(writer: &mut JsonlWriter, grant: &ResolvedGrant) -> Result<(), RunError> {
    let missing = |list: &[rupu_tools::Unavailable]| {
        list.iter()
            .map(|u| rupu_transcript::ToolGrantMissing {
                tool: u.tool.to_string(),
                missing: u.missing.iter().map(|s| s.as_str().to_string()).collect(),
            })
            .collect()
    };
    writer.write(&Event::ToolGrant {
        entries: grant
            .entries
            .values()
            .map(|e| rupu_transcript::ToolGrantEntry {
                remote: e.descriptor.remote_identity().map(|id| {
                    rupu_transcript::RemoteToolIdentity {
                        server: id.server.clone(),
                        tool: id.tool.clone(),
                    }
                }),
                tool: e.canonical.to_string(),
                reasons: e.reasons.iter().map(ToString::to_string).collect(),
            })
            .collect(),
        narrowed: grant.narrowed.iter().map(|t| t.to_string()).collect(),
        unavailable: missing(&grant.unavailable),
        skipped: missing(&grant.skipped),
    })?;
    for u in &grant.unavailable {
        writer.write(&Event::Notice {
            kind: rupu_tools::grant::UNAVAILABLE_NOTICE_KIND.into(),
            message: u.notice_message(),
        })?;
    }
    Ok(())
}

/// `skill_index`, then a `skill_load { via: preload }` per preloaded skill
/// (its body is in the system prompt) and a `skill_not_indexed` notice per
/// granted skill the model is never offered.
fn write_skill_index(
    writer: &mut JsonlWriter,
    skills: &rupu_skills::ResolvedSkills,
) -> Result<(), RunError> {
    let rows = skills
        .entries()
        .iter()
        .map(|g| rupu_transcript::SkillIndexEntry {
            name: g.name().to_owned(),
            layer: g.skill.layer.as_str().to_owned(),
            stamp: g.baseline_stamp.hex(),
            preload: g.preload,
            indexed: g.indexed,
            reason: g.reason.as_str().to_owned(),
            shipped: g.skill.shipped,
        })
        .collect();
    writer.write(&Event::SkillIndex { skills: rows })?;
    for g in skills.entries() {
        // A preloaded skill's hash was taken when the run resolved it, the
        // version its body in the system prompt has.
        if let Some(hash) = g.content_hash {
            writer.write(&Event::SkillLoad {
                name: g.name().to_owned(),
                layer: g.skill.layer.as_str().to_owned(),
                content_hash: hash.hex(),
                base_dir: g.skill.root.display().to_string(),
                via: "preload".into(),
            })?;
        } else if !g.indexed {
            writer.write(&Event::Notice {
                kind: "skill_not_indexed".into(),
                message: format!(
                    "skill {} is granted but marked disable-model-invocation, so the model is \
                     never offered it; preload it or invoke it from a session",
                    g.name()
                ),
            })?;
        }
    }
    Ok(())
}

/// A continued run's loaded set (spec 2026-10-12 §6): each skill the run it
/// continues had loaded that this run grants is recorded as loaded
/// (`via: continuation`, at the version the conversation holds), so every
/// transcript carries its own set; one it no longer grants is dropped with
/// a notice. A skill this run preloads is dropped quietly: its body is in
/// the system prompt. One of `missing` (a session's frozen skill this turn
/// can't give, already reported) stays in the set where it was, unrecorded,
/// so the turn after a reinstall re-attaches it. A name the carried set
/// holds twice is seeded once, at its later entry.
fn seed_loaded_skills(
    writer: &mut JsonlWriter,
    skills: Option<&rupu_skills::ResolvedSkills>,
    missing: &[rupu_skills::MissingSkill],
    loaded: &mut Vec<LoadedSkill>,
) -> Result<(), RunError> {
    let carried = std::mem::take(loaded);
    for (at, seeded) in carried.iter().enumerate() {
        if carried[at + 1..].iter().any(|l| l.name == seeded.name) {
            continue;
        }
        let seeded = seeded.clone();
        match skills.and_then(|s| s.get(&seeded.name)) {
            Some(g) if g.preload => {}
            Some(g) => {
                writer.write(&Event::SkillLoad {
                    name: seeded.name.clone(),
                    layer: g.skill.layer.as_str().to_owned(),
                    content_hash: seeded.content_hash.clone(),
                    base_dir: g.skill.root.display().to_string(),
                    via: "continuation".into(),
                })?;
                loaded.push(seeded);
            }
            None if missing.iter().any(|m| m.name == seeded.name) => loaded.push(seeded),
            None => writer.write(&Event::Notice {
                kind: "skill_missing".into(),
                message: format!(
                    "skill {} was loaded by the run this one continues but is not granted to \
                     this run; it is not re-attached",
                    seeded.name
                ),
            })?,
        }
    }
    Ok(())
}

/// A `skill_load { via: operator }` per skill the operator injected into
/// this turn, each moved to the end of `loaded` at the injected version.
/// [`crate::operator_turn`] injects only skills the run's set gives, from
/// that set's entry, so compaction re-attaches the skill that was injected.
fn record_operator_loads(
    writer: &mut JsonlWriter,
    loads: &[OperatorLoad],
    loaded: &mut Vec<LoadedSkill>,
) -> Result<(), RunError> {
    for l in loads {
        writer.write(&Event::SkillLoad {
            name: l.name.clone(),
            layer: l.layer.clone(),
            content_hash: l.content_hash.clone(),
            base_dir: l.base_dir.clone(),
            via: "operator".into(),
        })?;
        loaded.retain(|e| e.name != l.name);
        loaded.push(LoadedSkill {
            name: l.name.clone(),
            content_hash: l.content_hash.clone(),
        });
    }
    Ok(())
}

/// A successful `skills.load` (its `structured` keys): the `skill_load`
/// event, a `skill_changed` notice when the skill changed since the run's
/// index, a `skill_tools_missing` notice naming the tools it expects that
/// the run was not granted, and the skill moved to the end of `loaded`.
fn record_skill_load(
    writer: &mut JsonlWriter,
    grant: &ResolvedGrant,
    loaded: &mut Vec<LoadedSkill>,
    s: &serde_json::Value,
) -> Result<(), RunError> {
    let text = |k: &str| s[k].as_str().unwrap_or_default().to_owned();
    let name = text("skill");
    let content_hash = text("content_hash");
    writer.write(&Event::SkillLoad {
        name: name.clone(),
        layer: text("layer"),
        content_hash: content_hash.clone(),
        base_dir: text("base_dir"),
        via: "model".into(),
    })?;
    if s["changed"].as_bool() == Some(true) {
        writer.write(&Event::Notice {
            kind: "skill_changed".into(),
            message: format!(
                "skill {name} changed on disk since this run started; the model was given its \
                 current version"
            ),
        })?;
    }
    let missing: Vec<&str> = s["allowed_tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str())
        .filter(|t| !grant.offers(t))
        .collect();
    if !missing.is_empty() {
        writer.write(&Event::Notice {
            kind: "skill_tools_missing".into(),
            message: format!(
                "skill {name} expects tools this run was not granted: {}",
                missing.join(", ")
            ),
        })?;
    }
    loaded.retain(|l| l.name != name);
    loaded.push(LoadedSkill { name, content_hash });
    Ok(())
}

/// One `tool_audit` line for a tool call (every call ends in exactly one,
/// T10). `name` is the tool name the model used (as its `tool_call`
/// records it); `canonical` is what it resolved to, `None` when the run
/// offers no such tool.
fn tool_audit(
    grant: &ResolvedGrant,
    name: &str,
    canonical: Option<&str>,
    decision: String,
) -> Event {
    let restricted = grant.actions.is_some();
    Event::ToolAudit {
        tool: name.to_string(),
        declared: canonical.is_some_and(|c| grant.declared_by_actions(c)),
        granted: canonical.is_some_and(|c| grant.granted_before_narrowing(c)),
        blocked: decision != DECISION_ALLOWED && decision != "interrupted:outcome_unknown",
        restricted,
        reason: canonical
            .and_then(|c| grant.entry(c))
            .map(|e| e.reasons_string()),
        decision: Some(decision),
    }
}

const DECISION_ALLOWED: &str = "allowed";

/// The `tool_audit.decision` of a call the permission policy denied.
fn denied(reason: DenyReason) -> String {
    match reason {
        DenyReason::Readonly => "denied:readonly".into(),
        DenyReason::OperatorDenied => "denied:operator".into(),
    }
}

fn parse_file_edit_kind(s: &str) -> FileEditKind {
    match s {
        "create" => FileEditKind::Create,
        "delete" => FileEditKind::Delete,
        _ => FileEditKind::Modify,
    }
}

// ---------------------------------------------------------------------------
// on_tool_call callback test
// ---------------------------------------------------------------------------

#[cfg(test)]
mod on_tool_call_tests {
    use super::*;
    use rupu_providers::types::StopReason;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn on_tool_call_fires_once_per_tool_invocation() {
        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = calls.clone();
        let cb: OnToolCallCallback =
            Arc::new(move |step_id: &str, tool_name: &str, blocked: bool| {
                calls_clone
                    .lock()
                    .unwrap()
                    .push(format!("{step_id}:{tool_name}:{blocked}"));
            });

        // Two-turn script: turn 0 → tool use (read_file), turn 1 → final text.
        // The read_file tool needs a `path` input; we point it at a real
        // filesystem path (the runner.rs source file itself) so the call
        // succeeds and the agent proceeds to the final turn.
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_test.jsonl");

        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_read_1".into(),
                tool_name: "read_file".into(),
                tool_input: serde_json::json!({
                    "path": tmp_dir.path().to_str().unwrap_or("/tmp")
                }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantText {
                text: "done".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);

        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("test prompt"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(tmp_dir.path());
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_test_cb".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp_dir.path().to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: crate::Hooks {
                    on_tool_call: Some(cb),
                    on_usage: None,
                },
                pause: None,
                collectors: Vec::new(),
                transcript_path,
            },
            None,
            &Vec::new(),
        )
        .expect("grant");

        run_agent(opts).await.expect("agent run succeeds");

        let log = calls.lock().unwrap();
        assert_eq!(
            log.len(),
            1,
            "expected exactly one on_tool_call, got {log:?}"
        );
        assert!(
            log[0].starts_with("s1:"),
            "expected step_id 's1' prefix, got {}",
            log[0]
        );
    }

    #[derive(Default)]
    struct CaptureLog {
        begun: Vec<(String, String)>,
        finished_runs: Vec<String>,
    }

    struct RecordingCapture(Arc<Mutex<CaptureLog>>);
    struct RecordedCall;

    impl rupu_netflow::SubprocessCapture for RecordingCapture {
        fn begin(&self, call: rupu_netflow::CallAttribution) -> Box<dyn rupu_netflow::CaptureCall> {
            self.0
                .lock()
                .unwrap()
                .begun
                .push((call.run_id, call.tool_call_id));
            Box::new(RecordedCall)
        }
        fn run_finished(&self, run_id: &str) {
            self.0
                .lock()
                .unwrap()
                .finished_runs
                .push(run_id.to_string());
        }
    }

    impl rupu_netflow::CaptureCall for RecordedCall {
        fn shell_prefix(&self) -> Option<String> {
            None
        }
        fn spawned(&mut self, _pid: u32) {}
        fn finished(self: Box<Self>) {}
    }

    #[tokio::test]
    async fn runner_stamps_tool_call_id_and_calls_run_finished() {
        let log = Arc::new(Mutex::new(CaptureLog::default()));
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_netcap.jsonl");

        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_bash_net_1".into(),
                tool_name: "bash".into(),
                tool_input: serde_json::json!({ "command": "echo hi" }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_bash_net_2".into(),
                tool_name: "bash".into(),
                tool_input: serde_json::json!({ "command": "echo there" }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantText {
                text: "done".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);

        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("test prompt"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext {
                        workspace: rupu_tools::WorkspaceScope {
                            path: tmp_dir.path().to_path_buf(),
                            ..Default::default()
                        },
                        services: rupu_tools::ToolServices {
                            netflow_sink: Some(Arc::new(rupu_netflow::MemorySink::default())),
                            net_capture: Some(Arc::new(RecordingCapture(log.clone()))),
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_netcap".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp_dir.path().to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 6,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause: None,
                collectors: Vec::new(),
                transcript_path,
            },
            None,
            &Vec::new(),
        )
        .expect("grant");

        run_agent(opts).await.expect("agent run succeeds");

        let l = log.lock().unwrap();
        assert_eq!(
            l.begun,
            vec![
                ("run_netcap".to_string(), "call_bash_net_1".to_string()),
                ("run_netcap".to_string(), "call_bash_net_2".to_string()),
            ],
            "each bash call is attributed to its own tool-call id"
        );
        assert_eq!(l.finished_runs, vec!["run_netcap".to_string()]);
    }

    #[tokio::test]
    async fn engagement_tools_bypass_the_agent_tools_allowlist() {
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_test_engagement_tools.jsonl");

        // The run's active engagement: the built-in `network` profile.
        let engagement = Arc::new(
            rupu_coverage::builtin_registry()
                .unwrap()
                .active_set(&["network".to_string()])
                .unwrap(),
        );
        // Summary profile keeps the finding input compact; the registration
        // fix under test is independent of the findings profile.
        let findings = rupu_coverage::FindingWriteOptions {
            engagement: Some(engagement),
            ..Default::default()
        }
        .with_profile(rupu_coverage::FindingProfile::Summary);

        // turn 1: asset_mark a host; turn 2: report_finding on it; turn 3: stop.
        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_asset_1".into(),
                tool_name: "asset_mark".into(),
                tool_input: serde_json::json!({
                    "kind": "network:host",
                    "coordinates": [{ "t": "host", "v": "10.0.0.1" }],
                    "depth": "discovered"
                }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_report_1".into(),
                tool_name: "report_finding".into(),
                tool_input: serde_json::json!({
                    "scope": "host",
                    "target_ref": "10.0.0.1",
                    "summary": "Telnet exposed on the gateway",
                    "severity": "high",
                    "evidence": { "rationale": "nmap shows 23/tcp open" },
                    "asset": {
                        "kind": "network:host",
                        "coordinates": [{ "t": "host", "v": "10.0.0.1" }]
                    }
                }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantText {
                text: "done".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);

        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("test prompt"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext {
                        workspace: rupu_tools::WorkspaceScope {
                            path: tmp_dir.path().to_path_buf(),
                            ..Default::default()
                        },
                        services: rupu_tools::ToolServices {
                            findings: Some(findings),
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "cellgw-recon".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_test_engagement_tools".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp_dir.path().to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause: None,
                collectors: Vec::new(),
                transcript_path,
            },
            (Some(vec!["bash".to_string()])).as_deref(),
            &Vec::new(),
        )
        .expect("grant");

        let exit = run_agent_full(opts).await;
        let run = exit.result.expect("run ok");

        // Both coverage tool calls ran and neither errored.
        let tool_results: Vec<String> = run
            .final_messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                rupu_providers::types::ContentBlock::ToolResult {
                    content, is_error, ..
                } => {
                    assert!(!is_error, "a coverage tool call errored: {content}");
                    Some(content.clone())
                }
                _ => None,
            })
            .collect();
        assert!(
            tool_results.iter().any(|c| c.contains("depth")),
            "asset_mark did not run as a native tool: {tool_results:?}"
        );
        assert!(
            tool_results.iter().any(|c| c.contains("finding_id")),
            "report_finding did not run as a native tool: {tool_results:?}"
        );

        // The asset and the finding reached the ledger on disk.
        let target = rupu_coverage::target_id(tmp_dir.path(), "cellgw-recon");
        let paths = rupu_coverage::CoveragePaths::new(tmp_dir.path(), &target);
        let assets = rupu_coverage::read_assets(&paths.assets).expect("read assets");
        assert_eq!(assets.len(), 1, "expected one asset, got {assets:?}");
        let findings = rupu_coverage::read_findings(&paths).expect("read findings");
        assert_eq!(findings.len(), 1, "expected one finding, got {findings:?}");
    }

    #[tokio::test]
    async fn denied_tool_call_fires_on_tool_call_with_blocked_true_and_does_not_fail_the_run() {
        // `agent_tools` grants `read_file` only, so `bash` is never in the
        // run's grant or registry (W2's one registration loop). The model calls `bash`
        // anyway (e.g. a step's `actions:` narrowed it away after the
        // model's context still remembers it, or a hallucinated call) —
        // this must fire `on_tool_call` with `blocked == true`, feed the
        // model a tool error, and let the run complete normally (NOT a
        // hard run failure).
        let calls: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = calls.clone();
        let cb: OnToolCallCallback =
            Arc::new(move |step_id: &str, tool_name: &str, blocked: bool| {
                calls_clone.lock().unwrap().push((
                    step_id.to_string(),
                    tool_name.to_string(),
                    blocked,
                ));
            });

        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_test_denied.jsonl");

        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_bash_1".into(),
                tool_name: "bash".into(),
                tool_input: serde_json::json!({ "command": "echo hi" }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantText {
                text: "done".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);

        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("test prompt"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(tmp_dir.path());
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_test_denied".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp_dir.path().to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: crate::Hooks {
                    on_tool_call: Some(cb),
                    on_usage: None,
                },
                pause: None,
                collectors: Vec::new(),
                transcript_path: transcript_path.clone(),
            },
            (Some(vec!["read_file".to_string()])).as_deref(),
            &Vec::new(),
        )
        .expect("grant");

        let result = run_agent(opts)
            .await
            .expect("a denied tool call must not fail the whole run");
        assert_eq!(result.status, RunStatus::Ok, "run must complete Ok");

        let log = calls.lock().unwrap();
        assert_eq!(
            log.len(),
            1,
            "expected exactly one on_tool_call, got {log:?}"
        );
        assert_eq!(log[0], ("s1".to_string(), "bash".to_string(), true));

        // The model got a tool error back, not a hard failure.
        let events: Vec<Event> = rupu_transcript::JsonlReader::iter(&transcript_path)
            .expect("transcript readable")
            .filter_map(Result::ok)
            .collect();
        let saw_tool_error = events.iter().any(|e| {
            matches!(
                e,
                Event::ToolResult { error: Some(msg), .. } if msg.contains("unknown tool: bash")
            )
        });
        assert!(
            saw_tool_error,
            "expected a tool-error ToolResult for the denied call; got {events:?}"
        );
    }

    #[tokio::test]
    async fn readonly_mode_mcp_write_denial_fires_on_tool_call_with_blocked_true() {
        // Regression (tool_audit CRITICAL 1): `issues.create` IS in the
        // registry (agent_tools: None -> the default grant, every connector
        // tool), so this call is not the registry-lookup denial
        // `denied_tool_call_...` above covers: the permission policy denies
        // it on its `external` effect. Before the fix, `on_tool_call` fired
        // with a hardcoded `blocked: false` — a false negative in the audit
        // trail for exactly this case. It must report `blocked: true`.
        let calls: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = calls.clone();
        let cb: OnToolCallCallback =
            Arc::new(move |step_id: &str, tool_name: &str, blocked: bool| {
                calls_clone.lock().unwrap().push((
                    step_id.to_string(),
                    tool_name.to_string(),
                    blocked,
                ));
            });

        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_test_readonly_denied.jsonl");

        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_issues_create_1".into(),
                tool_name: "issues.create".into(),
                tool_input: serde_json::json!({
                    "repo": "acme/widgets",
                    "title": "t",
                    "body": "b"
                }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantText {
                text: "done".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);

        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("test prompt"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::unattended(PermissionMode::Readonly),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(tmp_dir.path());
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_readonly_denied".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp_dir.path().to_path_buf();
                    tc.services.scm = Some(Arc::new(rupu_scm::Registry::default()));
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: crate::Hooks {
                    on_tool_call: Some(cb),
                    on_usage: None,
                },
                pause: None,
                collectors: Vec::new(),
                transcript_path,
            },
            None,
            &Vec::new(),
        )
        .expect("grant");

        let result = run_agent(opts)
            .await
            .expect("a denied tool call must not fail the whole run");
        assert_eq!(result.status, RunStatus::Ok, "run must complete Ok");

        let log = calls.lock().unwrap();
        assert_eq!(
            log.len(),
            1,
            "expected exactly one on_tool_call, got {log:?}"
        );
        assert_eq!(
            log[0],
            ("s1".to_string(), "issues.create".to_string(), true),
            "readonly-mode write denial must report blocked: true, got {log:?}"
        );
    }

    #[tokio::test]
    async fn run_start_records_codename_and_prompt_carries_call_sign() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("t.jsonl");
        let provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "done".into(),
            stop: StopReason::EndTurn,
            input_tokens: 1,
            output_tokens: 1,
        }]);
        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("go"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(tmp.path());
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        codename: Some("jade-reef/heron#3".into()),
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_codename".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp.path().to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause: None,
                collectors: Vec::new(),
                transcript_path: transcript.clone(),
            },
            None,
            &Vec::new(),
        )
        .expect("grant");
        let result = run_agent(opts).await.unwrap();
        assert_eq!(result.status, RunStatus::Ok);

        let first = rupu_transcript::JsonlReader::iter(&transcript)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        match first {
            rupu_transcript::Event::RunStart {
                codename,
                system_prompt,
                ..
            } => {
                assert_eq!(codename.as_deref(), Some("jade-reef/heron#3"));
                let sp = system_prompt.unwrap();
                assert!(
                    sp.contains("Your call sign in this run is `heron#3` (crew `jade-reef`)"),
                    "{sp}"
                );
            }
            other => panic!("first event must be RunStart, got {other:?}"),
        }
    }

    #[test]
    fn call_sign_line_ignores_garbage() {
        assert!(call_sign_line("not a codename").is_none());
        assert!(call_sign_line("jade-reef").is_none());
    }

    #[tokio::test]
    async fn final_answer_cut_off_by_max_tokens_is_continued_not_accepted() {
        // A final assistant turn cut off at the output limit is not an
        // answer (spec 2026-10-01 §5.3): rung 0 continues it with the
        // truncation note — a conversation that ends in a user message, so
        // no provider sees an assistant-final request — and the run succeeds
        // only on the continuation's normal stop.
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_test.jsonl");

        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantText {
                text: "All done — final answer, cut off".into(),
                stop: StopReason::MaxTokens,
                input_tokens: 1,
                output_tokens: 1,
            },
            ScriptedTurn::AssistantText {
                text: " at the limit.".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);

        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("do the thing"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(tmp_dir.path());
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_terminate_no_tools".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp_dir.path().to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause: None,
                collectors: Vec::new(),
                transcript_path,
            },
            None,
            &Vec::new(),
        )
        .expect("grant");

        let result = run_agent(opts)
            .await
            .expect("run should complete cleanly, not loop into an exhausted script");
        assert_eq!(
            result.status,
            RunStatus::Ok,
            "the continued answer completes Ok"
        );
        assert_eq!(
            result.turns, 2,
            "the truncated turn plus its continuation, then stop"
        );
    }

    #[tokio::test]
    async fn usage_records_requested_model_and_served_model_separately() {
        // The provider echoes a served id ("mock-1") that differs from the
        // requested model. The Usage event must attribute spend to the
        // *requested* model and stash the served id in `served_model`.
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_usage_model.jsonl");

        let provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "done".into(),
            stop: StopReason::EndTurn,
            input_tokens: 7,
            output_tokens: 3,
        }]);

        let opts = crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("do the thing"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(tmp_dir.path());
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "anthropic".into(),
                        model: "claude-opus-4-8".into(),
                        run_id: "run_usage_model".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = tmp_dir.path().to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause: None,
                collectors: Vec::new(),
                transcript_path: transcript_path.clone(),
            },
            None,
            &Vec::new(),
        )
        .expect("grant");

        run_agent(opts).await.expect("agent run succeeds");

        let body = std::fs::read_to_string(&transcript_path).expect("read transcript");
        let usage = body
            .lines()
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .find_map(|ev| match ev {
                Event::Usage {
                    model,
                    served_model,
                    ..
                } => Some((model, served_model)),
                _ => None,
            })
            .expect("transcript has a Usage event");
        assert_eq!(usage.0, "claude-opus-4-8", "model is the requested model");
        assert_eq!(
            usage.1.as_deref(),
            Some("mock-1"),
            "served_model is the provider-echoed id when it differs"
        );
    }

    /// I-48 binding test: a Gemini turn that reports `thoughtsTokenCount`
    /// (modeled here as `Usage.reasoning_tokens`, since the JSON parse
    /// itself is covered in rupu-providers) must produce BOTH a higher
    /// persisted `Usage.output_tokens` AND a higher dollar cost than an
    /// otherwise-identical response with no reasoning tokens. A
    /// usage-struct assertion alone wouldn't prove the money is right —
    /// this runs the real accounting path (`runner.rs`'s `billable_output_tokens`)
    /// end to end into `ModelPricing::cost_usd`.
    #[tokio::test]
    async fn gemini_reasoning_tokens_increase_run_totals_and_cost() {
        use rupu_config::ModelPricing;

        async fn run_with_reasoning(reasoning_tokens: u32) -> (u64, f64) {
            let tmp_dir = tempfile::tempdir().expect("tmpdir");
            let transcript_path = tmp_dir.path().join("run_reasoning.jsonl");

            let provider = MockProvider::new(vec![ScriptedTurn::AssistantTextWithUsage {
                text: "The answer is 42.".into(),
                stop: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 15,
                    output_tokens: 8,
                    cached_tokens: 0,
                    cache_write_tokens: 0,
                    cache_write_long_tokens: 0,
                    cache_write_unreported: false,
                    reasoning_tokens,
                },
            }]);

            let opts = crate::grant::with_grant(
                AgentRunOpts {
                    system_prompt: "test".into(),
                    prompt: crate::UserTurn::new("do the thing"),
                    provider: Box::new(provider),
                    limits: rupu_providers::model_limits::ModelLimits::unknown(),
                    recovery: Default::default(),
                    permission: rupu_tools::PermissionPolicy::bypass(),
                    grant: Default::default(),
                    alias_scope: Default::default(),
                    tool_context: {
                        let mut tc = rupu_tools::ToolContext::in_workspace(tmp_dir.path());
                        tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                            agent: "test-agent".into(),
                            provider: "google".into(),
                            model: "gemini-2.5-pro".into(),
                            run_id: "run_reasoning".into(),
                            step_id: Some("s1".into()),
                            ..Default::default()
                        });
                        tc.workspace.id = "ws_test".into();
                        tc.workspace.path = tmp_dir.path().to_path_buf();
                        tc
                    },
                    pins: Default::default(),
                    concerns: None,
                    max_turns: 5,
                    stream: crate::StreamOpts {
                        no_stream: true,
                        suppress_stdout: false,
                        on_stream_event: None,
                    },
                    hooks: Default::default(),
                    pause: None,
                    collectors: Vec::new(),
                    transcript_path: transcript_path.clone(),
                },
                None,
                &Vec::new(),
            )
            .expect("grant");

            let result = run_agent(opts).await.expect("agent run succeeds");

            let body = std::fs::read_to_string(&transcript_path).expect("read transcript");
            let persisted_output_tokens = body
                .lines()
                .filter_map(|l| serde_json::from_str::<Event>(l).ok())
                .find_map(|ev| match ev {
                    Event::Usage { output_tokens, .. } => Some(output_tokens as u64),
                    _ => None,
                })
                .expect("transcript has a Usage event");
            assert_eq!(
                persisted_output_tokens, result.total_tokens_out,
                "the single-turn persisted Usage event and the run total must agree"
            );

            let pricing = ModelPricing {
                input_per_mtok: 1.25,
                output_per_mtok: 10.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            };
            // This Gemini fixture reports no cache reads or writes (the
            // scripted `Usage` above zeroes both), so 0 is the real count.
            let cost = pricing.cost_usd(result.total_tokens_in, result.total_tokens_out, 0, 0);
            (result.total_tokens_out, cost)
        }

        let (tokens_without_thinking, cost_without_thinking) = run_with_reasoning(0).await;
        let (tokens_with_thinking, cost_with_thinking) = run_with_reasoning(200).await;

        assert_eq!(
            tokens_without_thinking, 8,
            "no reasoning tokens: run total is exactly candidatesTokenCount"
        );
        assert_eq!(
            tokens_with_thinking, 208,
            "reasoning tokens must be added to the run's output-token total, not dropped"
        );
        assert!(
            cost_with_thinking > cost_without_thinking,
            "cost_with_thinking={cost_with_thinking} cost_without_thinking={cost_without_thinking}: \
             a thinking response must cost strictly more, not be billed as if it never thought"
        );
    }
}

#[cfg(test)]
mod tool_result_clamp_tests {
    use super::{clamp_tool_result_text, MAX_TOOL_RESULT_BYTES};

    #[test]
    fn clamp_tool_result_text_truncates_large_payloads() {
        let raw = "a".repeat(MAX_TOOL_RESULT_BYTES + 64);
        let clamped = clamp_tool_result_text(&raw);
        assert!(clamped.len() < raw.len());
        assert!(clamped.contains("[truncated "));
    }
}

#[cfg(test)]
mod retry_tests {
    use super::{is_retryable_provider_error, retry_backoff, MAX_HTTP_RETRIES};
    use rupu_providers::ProviderError as E;

    #[test]
    fn transient_errors_are_retried() {
        assert!(is_retryable_provider_error(&E::Http(
            "error decoding response body".into()
        )));
        assert!(is_retryable_provider_error(&E::UnexpectedEndOfStream));
        assert!(is_retryable_provider_error(&E::SseParse(
            "bad chunk".into()
        )));
        assert!(is_retryable_provider_error(&E::Json("truncated".into())));
        assert!(is_retryable_provider_error(&E::api(
            "mock",
            503,
            "unavailable"
        )));
        assert!(is_retryable_provider_error(&E::api(
            "mock",
            429,
            "slow down"
        )));
        assert!(is_retryable_provider_error(&E::IncompleteStream(
            "no message_stop".into()
        )));
    }

    #[test]
    fn config_and_client_errors_fail_fast() {
        // The oracle "unknown provider" case is AuthConfig — must NOT spin.
        assert!(!is_retryable_provider_error(&E::AuthConfig(
            "oracle: unknown provider: oracle".into()
        )));
        assert!(!is_retryable_provider_error(&E::api(
            "mock",
            400,
            "max_tokens too large"
        )));
        assert!(!is_retryable_provider_error(&E::api(
            "mock", 404, "no model"
        )));
    }

    #[test]
    fn backoff_is_capped_exponential() {
        assert_eq!(retry_backoff(1).as_millis(), 250);
        assert_eq!(retry_backoff(2).as_millis(), 500);
        assert_eq!(retry_backoff(6).as_millis(), 8000);
        // Capped: all further attempts stay at 8s.
        assert_eq!(retry_backoff(MAX_HTTP_RETRIES).as_millis(), 8000);
    }
}

#[cfg(test)]
mod context_trim_tests {
    use super::trim_oldest_exchange;
    use rupu_providers::types::{ContentBlock, Message, Role};

    fn user_msg(text: &str) -> Message {
        Message::user(text)
    }

    fn assistant_msg(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    #[test]
    fn trim_drops_indices_1_and_2_from_5_message_list() {
        // [user0, assistant1, user2, assistant3, user4]
        // After trim: [user0, assistant3, user4]
        let mut msgs = vec![
            user_msg("anchor"),
            assistant_msg("first assistant"),
            user_msg("first tool result"),
            assistant_msg("second assistant"),
            user_msg("second tool result"),
        ];
        let dropped = trim_oldest_exchange(&mut msgs);
        assert_eq!(dropped, 2, "should drop 2 messages");
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, Role::User);
        // msgs[0] is still the anchor
        assert_eq!(msgs[1].role, Role::Assistant);
        assert_eq!(msgs[2].role, Role::User);
        // Verify the right messages remain
        match &msgs[1].content[0] {
            ContentBlock::Text { text } => assert_eq!(text, "second assistant"),
            _ => panic!("expected text block"),
        }
    }

    #[test]
    fn trim_returns_0_for_list_shorter_than_4() {
        // 3-message list: nothing safe to drop
        let mut msgs = vec![
            user_msg("anchor"),
            assistant_msg("assistant"),
            user_msg("user"),
        ];
        assert_eq!(trim_oldest_exchange(&mut msgs), 0);
        assert_eq!(msgs.len(), 3, "list must be unchanged");
    }

    #[test]
    fn trim_returns_0_for_2_message_list() {
        let mut msgs = vec![user_msg("hi"), assistant_msg("hello")];
        assert_eq!(trim_oldest_exchange(&mut msgs), 0);
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn repeated_trim_shrinks_until_0() {
        // 7-message list: [u, a, u, a, u, a, u]
        // trim 1: [u, a, u, a, u] (dropped indices 1,2)
        // trim 2: [u, a, u]       (dropped indices 1,2)
        // trim 3: returns 0 (len < 4)
        let mut msgs = vec![
            user_msg("u0"),
            assistant_msg("a1"),
            user_msg("u2"),
            assistant_msg("a3"),
            user_msg("u4"),
            assistant_msg("a5"),
            user_msg("u6"),
        ];
        assert_eq!(trim_oldest_exchange(&mut msgs), 2);
        assert_eq!(msgs.len(), 5);
        assert_eq!(trim_oldest_exchange(&mut msgs), 2);
        assert_eq!(msgs.len(), 3);
        assert_eq!(trim_oldest_exchange(&mut msgs), 0);
        assert_eq!(msgs.len(), 3, "no further shrinkage when len < 4");
    }
}

// ---------------------------------------------------------------------------
// Mock provider for tests. Public so rupu-cli integration tests can reuse.
// ---------------------------------------------------------------------------

/// One scripted assistant turn the [`MockProvider`] will replay.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum ScriptedTurn {
    AssistantText {
        text: String,
        stop: StopReason,
        /// Token counts reported in the mock response. Defaults to 1/1 when
        /// omitted so existing scripts stay valid.
        #[serde(default = "default_mock_tokens")]
        input_tokens: u32,
        #[serde(default = "default_mock_tokens")]
        output_tokens: u32,
    },
    AssistantToolUse {
        text: Option<String>,
        tool_id: String,
        tool_name: String,
        tool_input: serde_json::Value,
        stop: StopReason,
    },
    /// Like `AssistantText`, but carries a full [`Usage`] (including
    /// `reasoning_tokens`) instead of the bare input/output pair —
    /// needed to script a Gemini-shaped thinking response for I-48 tests.
    AssistantTextWithUsage {
        text: String,
        stop: StopReason,
        usage: Usage,
    },
    /// Like `AssistantBlocks`, but carries a full [`Usage`] instead of the
    /// fixed 1/1 — needed to script a tool-use turn with specific token
    /// counts (e.g. usage-hook / compaction-trigger tests).
    AssistantBlocksWithUsage {
        content: Vec<ContentBlock>,
        stop: StopReason,
        usage: Usage,
    },
    /// Replay an arbitrary block sequence verbatim. Use when a turn's exact
    /// block shape matters — e.g. `Reasoning` before `Text`, or several `Text`
    /// blocks in one turn — which the higher-level variants can't express.
    AssistantBlocks {
        content: Vec<ContentBlock>,
        stop: StopReason,
    },
    /// A reply carrying a full [`Stop`] (reason, the provider's wire value,
    /// refusal detail), for scripting outcomes the bare [`StopReason`]
    /// variants cannot express.
    Reply {
        content: Vec<ContentBlock>,
        stop: Stop,
        #[serde(default)]
        usage: Usage,
    },
    /// A structured provider error body, surfaced as
    /// `ProviderError::Reply`.
    ReplyError {
        body: ApiErrorBody,
    },
    ProviderError(String),
    /// The provider panics mid-send with this message: for a caller's
    /// handling of a task that panicked (a workflow runner's, say).
    Panic(String),
    /// `turn`, answered after `ms`: a model call still in flight when a test
    /// stops or kills the run.
    Slow {
        ms: u64,
        turn: Box<ScriptedTurn>,
    },
}

fn default_mock_tokens() -> u32 {
    1
}

/// In-memory `LlmProvider` that replays a fixed script. Used by tests
/// in `rupu-agent` and (later) `rupu-cli`.
pub struct MockProvider {
    script: std::sync::Mutex<std::collections::VecDeque<ScriptedTurn>>,
    provider_id: rupu_providers::ProviderId,
}

impl MockProvider {
    pub fn new(turns: Vec<ScriptedTurn>) -> Self {
        Self {
            script: std::sync::Mutex::new(turns.into()),
            provider_id: rupu_providers::ProviderId::Anthropic,
        }
    }

    /// Report a different provider id (default `Anthropic`), for tests of
    /// provider-specific handling.
    pub fn with_provider_id(mut self, id: rupu_providers::ProviderId) -> Self {
        self.provider_id = id;
        self
    }

    /// The label recorded on every synthetic stop this mock builds.
    fn provider_label(&self) -> &'static str {
        "mock"
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    async fn send(
        &mut self,
        _req: &LlmRequest,
    ) -> Result<LlmResponse, rupu_providers::ProviderError> {
        let label = self.provider_label();
        let next = {
            let mut q = self.script.lock().unwrap();
            q.pop_front()
        };
        // `Other` (not `Http`) deliberately: `is_retryable_provider_error`
        // retries `Http` up to `MAX_HTTP_RETRIES` with real `tokio::time::sleep`
        // backoff (~48s total). A scripted failure represents a test's
        // intentional, permanent "this step fails" fixture, not a transient
        // network blip — mapping it to `Http` made the send loop retry it,
        // draining the single scripted turn on attempt 2 and surfacing
        // "mock script exhausted" instead of the test's own message (I-4).
        let mut turn = next.ok_or_else(|| {
            rupu_providers::ProviderError::Other(anyhow::anyhow!("mock script exhausted"))
        })?;
        while let ScriptedTurn::Slow { ms, turn: later } = turn {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            turn = *later;
        }
        match turn {
            ScriptedTurn::ProviderError(e) => {
                Err(rupu_providers::ProviderError::Other(anyhow::anyhow!(e)))
            }
            ScriptedTurn::Panic(message) => panic!("{message}"),
            ScriptedTurn::Slow { .. } => unreachable!("unwrapped above"),
            ScriptedTurn::Reply {
                content,
                stop,
                usage,
            } => Ok(LlmResponse {
                id: "mock".to_string(),
                model: "mock-1".to_string(),
                content,
                stop,
                usage,
            }),
            ScriptedTurn::ReplyError { body } => {
                Err(rupu_providers::ProviderError::Reply(Box::new(body)))
            }
            ScriptedTurn::AssistantText {
                text,
                stop,
                input_tokens,
                output_tokens,
            } => Ok(LlmResponse {
                id: "mock".to_string(),
                model: "mock-1".to_string(),
                content: vec![ContentBlock::Text { text }],
                stop: Stop::synthetic(stop, label),
                usage: Usage {
                    input_tokens,
                    output_tokens,
                    ..Default::default()
                },
            }),
            ScriptedTurn::AssistantBlocks { content, stop } => Ok(LlmResponse {
                id: "mock".to_string(),
                model: "mock-1".to_string(),
                content,
                stop: Stop::synthetic(stop, label),
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    ..Default::default()
                },
            }),
            ScriptedTurn::AssistantBlocksWithUsage {
                content,
                stop,
                usage,
            } => Ok(LlmResponse {
                id: "mock".to_string(),
                model: "mock-1".to_string(),
                content,
                stop: Stop::synthetic(stop, label),
                usage,
            }),
            ScriptedTurn::AssistantTextWithUsage { text, stop, usage } => Ok(LlmResponse {
                id: "mock".to_string(),
                model: "mock-1".to_string(),
                content: vec![ContentBlock::Text { text }],
                stop: Stop::synthetic(stop, label),
                usage,
            }),
            ScriptedTurn::AssistantToolUse {
                text,
                tool_id,
                tool_name,
                tool_input,
                stop,
            } => {
                let mut blocks = Vec::new();
                if let Some(t) = text {
                    blocks.push(ContentBlock::Text { text: t });
                }
                blocks.push(ContentBlock::ToolUse {
                    id: tool_id,
                    name: tool_name,
                    input: tool_input,
                });
                Ok(LlmResponse {
                    id: "mock".to_string(),
                    model: "mock-1".to_string(),
                    content: blocks,
                    stop: Stop::synthetic(stop, label),
                    usage: Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                        ..Default::default()
                    },
                })
            }
        }
    }

    async fn stream(
        &mut self,
        req: &LlmRequest,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<LlmResponse, rupu_providers::ProviderError> {
        // For v0 the mock doesn't actually stream — it just calls send.
        self.send(req).await
    }

    fn default_model(&self) -> &str {
        "mock-1"
    }

    fn provider_id(&self) -> rupu_providers::ProviderId {
        self.provider_id
    }
}

/// Like [`MockProvider`], but stores every received [`LlmRequest`] for
/// post-run assertion. Use in tests that need to verify the runner's
/// outbound request shape (e.g., that `tools` is populated).
pub struct CapturingMockProvider {
    inner: MockProvider,
    /// Captured requests in the order they were sent. Populated by
    /// `send` calls.
    pub captured: std::sync::Arc<std::sync::Mutex<Vec<LlmRequest>>>,
}

impl CapturingMockProvider {
    pub fn new(turns: Vec<ScriptedTurn>) -> Self {
        Self {
            inner: MockProvider::new(turns),
            captured: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// Snapshot of captured requests. Call after `run_agent` returns.
    pub fn captured_requests(&self) -> Vec<LlmRequest> {
        self.captured.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmProvider for CapturingMockProvider {
    async fn send(
        &mut self,
        req: &LlmRequest,
    ) -> Result<LlmResponse, rupu_providers::ProviderError> {
        self.captured.lock().unwrap().push(req.clone());
        self.inner.send(req).await
    }

    async fn stream(
        &mut self,
        req: &LlmRequest,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<LlmResponse, rupu_providers::ProviderError> {
        self.captured.lock().unwrap().push(req.clone());
        self.inner.stream(req, on_event).await
    }

    fn default_model(&self) -> &str {
        self.inner.default_model()
    }

    fn provider_id(&self) -> rupu_providers::ProviderId {
        self.inner.provider_id()
    }
}

#[cfg(test)]
mod compaction_tests {
    use super::*;
    use rupu_providers::types::{ContentBlock, Message, Role};

    fn text_msg(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    fn tool_use_msg() -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({"path": "/foo"}),
            }],
        }
    }

    /// A budget whose summariser requests are bounded by nothing: the
    /// tests whose subject is not the summary input cap.
    fn uncapped(threshold: u64) -> CompactionBudget {
        CompactionBudget {
            threshold,
            summary_input_cap: u64::MAX,
        }
    }

    fn tool_result_msg() -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: "file content here".to_string(),
                is_error: false,
            }],
        }
    }

    #[test]
    fn estimate_tokens_monotonic_and_approx_chars_over_4() {
        let msgs_short = vec![text_msg(Role::User, "hello")];
        let msgs_long = vec![text_msg(
            Role::User,
            "hello world this is a longer message that has many chars",
        )];
        let short = estimate_tokens(&msgs_short);
        let long = estimate_tokens(&msgs_long);
        assert!(long > short, "longer message should estimate more tokens");
        // "hello" → 5/4 = 1
        assert_eq!(short, 1);
        // 56 chars / 4 = 14
        assert_eq!(long, 14);
    }

    #[test]
    fn partition_keeps_last_2_and_returns_middle() {
        // 10-message alternating convo
        let mut msgs = vec![text_msg(Role::User, "task")];
        for i in 0..4 {
            msgs.push(text_msg(Role::Assistant, &format!("assistant {i}")));
            msgs.push(text_msg(Role::User, &format!("user {i}")));
        }
        // msgs has 9 messages: [task, a0, u0, a1, u1, a2, u2, a3, u3]
        // With very small char budget (4 chars), we still keep at least 2.
        let result = partition_for_compaction(&msgs, 4);
        assert!(result.is_some(), "should partition a 9-message convo");
        let (middle_start, recent_start) = result.unwrap();
        assert_eq!(middle_start, 1);
        assert!(
            recent_start >= msgs.len() - 2,
            "recent should include at least last 2"
        );
        assert!(recent_start > middle_start, "middle must be non-empty");
    }

    #[test]
    fn partition_tiny_convo_returns_none() {
        // 2-message convo: [task, assistant] — nothing to summarise
        let msgs = vec![
            text_msg(Role::User, "task"),
            text_msg(Role::Assistant, "done"),
        ];
        // Budget in chars: 4000 chars (well above the tiny convo)
        assert_eq!(partition_for_compaction(&msgs, 4000), None);
    }

    #[test]
    fn partition_does_not_split_tool_use_tool_result_pair() {
        // [task, assistant_text, assistant_tool_use, user_tool_result, assistant_final]
        let msgs = vec![
            text_msg(Role::User, "task"),
            text_msg(Role::Assistant, "step 1"),
            tool_use_msg(),
            tool_result_msg(),
            text_msg(Role::Assistant, "step 2"),
        ];
        // With a very small char budget (4), recent_start might initially land on the tool_result msg.
        // The pair-protection should move it back to include the tool_use assistant msg.
        let result = partition_for_compaction(&msgs, 4);
        if let Some((_, recent_start)) = result {
            // If recent_start points into the tool_use/tool_result pair,
            // it must start at the assistant tool_use, not the user tool_result.
            if recent_start < msgs.len() {
                assert!(
                    !(msgs[recent_start].role == Role::User
                        && msgs[recent_start]
                            .content
                            .iter()
                            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
                        && recent_start > 0
                        && msgs[recent_start - 1].role == Role::Assistant
                        && msgs[recent_start - 1]
                            .content
                            .iter()
                            .any(|b| matches!(b, ContentBlock::ToolUse { .. }))),
                    "recent_start must not split a tool_use/tool_result pair"
                );
            }
        }
    }

    /// Regression test for the dense-content compaction bug.
    ///
    /// Before the fix, `partition_for_compaction` used `estimate_tokens` (chars/4)
    /// against a token budget (`context_window_tokens / 2`). For code/JSON-heavy
    /// conversations the chars/4 estimate undercounts real tokens ~2x, so a history
    /// that is really ~990k tokens looked like ~520k estimated tokens — within the
    /// ~500k budget — and the entire history was treated as "recent", leaving nothing
    /// to summarize. This test asserts that a char budget well below the total chars
    /// of a dense conversation correctly identifies a non-empty middle section.
    /// The recent-history budget is honoured: beyond the two messages always
    /// kept, older messages stay verbatim while they fit. (It used to stop at
    /// exactly two whatever the budget, so the budget — and every threshold
    /// it was derived from — had no effect.)
    #[test]
    fn partition_keeps_recent_messages_while_they_fit_the_budget() {
        let chunk = "x".repeat(1000);
        let mut msgs = vec![text_msg(Role::User, &chunk)];
        for _ in 0..4 {
            msgs.push(text_msg(Role::Assistant, &chunk));
            msgs.push(text_msg(Role::User, &chunk));
        }
        // 9 messages of 1000 chars: a 3500-char budget keeps the last three.
        assert_eq!(
            partition_for_compaction(&msgs, 3_500),
            Some((1, msgs.len() - 3))
        );
        // A budget smaller than two messages still keeps the minimum two.
        assert_eq!(
            partition_for_compaction(&msgs, 10),
            Some((1, msgs.len() - 2))
        );
        // A budget covering everything after the task leaves no middle.
        assert_eq!(partition_for_compaction(&msgs, 1_000_000), None);
    }

    #[test]
    fn partition_budget_in_chars_reclaims_middle_for_dense_content() {
        // Build 8 messages with large char payloads (simulating JSON/code content).
        let dense_chunk = "x".repeat(50_000); // 50k chars per message
        let mut msgs = vec![text_msg(Role::User, "task")];
        for i in 0..3 {
            msgs.push(text_msg(
                Role::Assistant,
                &format!("assistant {i}: {dense_chunk}"),
            ));
            msgs.push(text_msg(Role::User, &format!("user {i}: {dense_chunk}")));
        }
        msgs.push(text_msg(
            Role::Assistant,
            &format!("final assistant: {dense_chunk}"),
        ));
        // Total: 1 task + 3 assistant + 3 user + 1 assistant = 8 messages
        // Each of the 7 non-task messages has ~50k+ chars → ~350k total chars.

        // recent_budget_chars = 60k chars → only fits 1 message (~50k chars),
        // meaning recent_start > 1 and there IS a non-empty middle to summarize.
        let recent_budget_chars = 60_000usize;
        let result = partition_for_compaction(&msgs, recent_budget_chars);

        assert!(
            result.is_some(),
            "dense conversation with small char budget must find a middle section"
        );
        let (middle_start, recent_start) = result.unwrap();
        assert_eq!(middle_start, 1, "task is always at index 0");
        assert!(
            recent_start > 1,
            "recent_start must be > 1 so there is something in the middle to summarize; got {recent_start}"
        );

        // Verify the middle is non-empty.
        assert!(
            recent_start > middle_start,
            "middle (messages[{middle_start}..{recent_start}]) must be non-empty"
        );
    }

    /// Calibration sanity check: when the provider reports ~2× the chars/4 estimate
    /// (as happens with dense code), the derived recent_budget_chars should be
    /// roughly half what a naive chars/4==tokens assumption would give.
    #[test]
    fn calibration_halves_budget_when_tokens_are_2x_char_estimate() {
        // Construct a scenario: 400k chars of messages, chars/4 estimate = 100k tokens.
        // Provider actually reports 200k tokens (2× the estimate).
        let total_chars: usize = 400_000;
        let last_input_tokens: u32 = 200_000;

        // Compute tokens_per_char (mirroring compact_context logic).
        let tokens_per_char = (last_input_tokens as f64 / total_chars.max(1) as f64).max(0.25_f64);

        // Threshold at 75% of 1M window = 750k tokens; target recent = half = 375k tokens.
        let threshold: u64 = 750_000;
        let target_recent_tokens = (threshold / 2) as f64;
        let recent_budget_chars = (target_recent_tokens / tokens_per_char) as usize;

        // Naive chars/4 path: recent_budget_tokens = window/2 = 500k tokens.
        // In chars that would be 500k * 4 = 2_000_000 chars.
        // Calibrated path with 2x real density: recent_budget_chars ≈ 375k / 0.5 = 750_000 chars.
        // So calibrated is ~750k vs naive ~2M — roughly 2.7× smaller.
        // The key property: calibrated_budget < naive_budget by a significant factor.
        let naive_budget_chars: usize = 2_000_000;
        assert!(
            recent_budget_chars < naive_budget_chars / 2,
            "calibrated char budget ({recent_budget_chars}) should be much smaller than naive budget ({naive_budget_chars}) when real tokens are 2x the estimate"
        );
    }

    #[test]
    fn rebuild_compacted_starts_with_user_and_contains_summary() {
        let recent = vec![
            text_msg(Role::Assistant, "recent assistant turn"),
            text_msg(Role::User, "recent user turn"),
        ];
        let result = rebuild_compacted("do the task", "summary here", recent.clone());
        assert!(!result.is_empty());
        assert_eq!(result[0].role, Role::User, "first message must be user");
        let texts: Vec<&str> = result[0]
            .content
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text } => text.as_str(),
                _ => panic!("expected text blocks"),
            })
            .collect();
        assert_eq!(texts[0], "do the task", "the task text is its own block");
        assert!(
            texts[1].starts_with(SUMMARY_MARKER) && texts[1].contains("summary here"),
            "the summary is its own marked block: {texts:?}"
        );
        // Recent messages are preserved after the task/summary message.
        assert_eq!(result.len(), 1 + recent.len());
        assert_eq!(result[1].role, Role::Assistant);
    }

    fn compaction_test_opts(
        provider: MockProvider,
        dir: &std::path::Path,
        transcript_path: &std::path::Path,
    ) -> AgentRunOpts {
        crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("task"),
                provider: Box::new(provider),
                limits: rupu_providers::model_limits::ModelLimits::unknown()
                    .with_input(1_000_000)
                    .with_percent(75),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(dir);
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_compact_test".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = dir.to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: false,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause: None,
                collectors: Vec::new(),
                transcript_path: transcript_path.to_path_buf(),
            },
            None,
            &Vec::new(),
        )
        .expect("grant")
    }

    #[tokio::test]
    async fn compact_context_returns_false_on_provider_error_and_leaves_messages_unchanged() {
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_compaction_test.jsonl");

        // Provider that errors on every call.
        let provider = MockProvider::new(vec![ScriptedTurn::ProviderError(
            "summary call failed".to_string(),
        )]);

        let mut opts = Run::new(compaction_test_opts(
            provider,
            tmp_dir.path(),
            &transcript_path,
        ));

        let mut messages = vec![
            Message::user("task"),
            Message::assistant("step 1"),
            Message::user("result 1"),
            Message::assistant("step 2"),
        ];
        let original_len = messages.len();

        let mut writer = JsonlWriter::create(&transcript_path).expect("writer");
        // Pass a realistic last_input_tokens (simulating 800k real tokens for
        // the 4-message test conversation).
        let result = compact_context(
            &mut messages,
            &mut opts,
            "run_compact_test",
            1,
            &mut writer,
            800_000,
        )
        .await;

        assert!(
            !result,
            "compact_context must return false on provider error"
        );
        assert_eq!(
            messages.len(),
            original_len,
            "messages must be unchanged after error"
        );
    }

    #[tokio::test]
    async fn compact_context_records_the_usage_of_a_rejected_summary() {
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_rejected_summary.jsonl");

        // A refused summary: billed, but its text must not replace history.
        let provider = MockProvider::new(vec![ScriptedTurn::Reply {
            content: vec![ContentBlock::Text {
                text: "I cannot help".to_string(),
            }],
            stop: Stop::synthetic(StopReason::Refusal, "mock"),
            usage: Usage {
                input_tokens: 700,
                output_tokens: 11,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                reasoning_tokens: 0,
            },
        }]);
        let mut opts = Run::new(compaction_test_opts(
            provider,
            tmp_dir.path(),
            &transcript_path,
        ));
        let seen: Arc<std::sync::Mutex<Vec<UsageTurn>>> = Arc::default();
        let sink = Arc::clone(&seen);
        opts.hooks.on_usage = Some(Arc::new(move |u: &UsageTurn| {
            sink.lock().unwrap().push(u.clone());
        }));

        let dense_chunk = "x".repeat(1000);
        let mut messages = vec![Message::user(&format!("task: {dense_chunk}"))];
        for i in 0..5 {
            messages.push(Message::assistant(&format!("a{i}: {dense_chunk}")));
            messages.push(Message::user(&format!("u{i}: {dense_chunk}")));
        }
        let original_len = messages.len();

        let mut writer = JsonlWriter::create(&transcript_path).expect("writer");
        let compacted = compact_context(
            &mut messages,
            &mut opts,
            "run_rejected_summary",
            1,
            &mut writer,
            900_000,
        )
        .await;
        writer.flush().expect("flush");

        assert!(!compacted, "a rejected summary is a failed compaction");
        assert_eq!(messages.len(), original_len, "history is untouched");

        let usage_events: Vec<Event> = rupu_transcript::JsonlReader::iter(&transcript_path)
            .expect("reader")
            .filter_map(Result::ok)
            .filter(|e| matches!(e, Event::Usage { .. }))
            .collect();
        assert_eq!(
            usage_events.len(),
            1,
            "the billed call is in the transcript"
        );
        match &usage_events[0] {
            Event::Usage {
                input_tokens,
                output_tokens,
                purpose,
                ..
            } => {
                assert_eq!(*input_tokens, 700);
                assert_eq!(*output_tokens, 11);
                assert_eq!(purpose.as_deref(), Some("compaction"));
            }
            other => panic!("expected a usage event, got {other:?}"),
        }
        let hooked = seen.lock().unwrap();
        assert_eq!(hooked.len(), 1, "on_usage fired once");
        assert_eq!(hooked[0].kind, UsageKind::Compaction);
        assert_eq!(hooked[0].input_tokens, 700);
        assert_eq!(hooked[0].output_tokens, 11);
    }

    /// The task text keeps a first block that merely starts like the
    /// re-attach marker (an operator's prompt): only a marker block after
    /// it is dropped.
    #[tokio::test]
    async fn compaction_drops_only_a_reattach_block_after_the_task() {
        let dense_chunk = "x".repeat(1000);
        let task = format!("{REATTACH_MARKER} is how my notes start. {dense_chunk}");
        let mut first = text_msg(Role::User, &task);
        first.content.push(ContentBlock::Text {
            text: format!("{REATTACH_MARKER}\nSKILL BODY"),
        });
        let mut msgs = vec![first];
        for i in 0..5 {
            msgs.push(text_msg(
                Role::Assistant,
                &format!("assistant {i}: {dense_chunk}"),
            ));
            msgs.push(text_msg(Role::User, &format!("user {i}: {dense_chunk}")));
        }
        let mut provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "SUMMARY".to_string(),
            stop: StopReason::EndTurn,
            input_tokens: 500,
            output_tokens: 10,
        }]);
        let outcome = compact_messages(&msgs, &mut provider, "mock-1", uncapped(800), 900)
            .await
            .expect("no provider error")
            .expect("should compact");
        let texts: Vec<&str> = outcome.messages[0]
            .content
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text } => text.as_str(),
                _ => panic!("expected text blocks"),
            })
            .collect();
        assert_eq!(texts, [task.as_str(), summary_block("SUMMARY").as_str()]);
    }

    #[tokio::test]
    async fn compact_messages_returns_outcome_with_mock_provider() {
        // Build a dense message list that will exceed compaction threshold.
        // Use a tiny window (1000 tokens) and many messages so partition finds a middle.
        let dense_chunk = "x".repeat(1000); // 1000 chars per message
        let mut msgs = vec![text_msg(Role::User, &format!("task: {dense_chunk}"))];
        for i in 0..5 {
            msgs.push(text_msg(
                Role::Assistant,
                &format!("assistant {i}: {dense_chunk}"),
            ));
            msgs.push(text_msg(Role::User, &format!("user {i}: {dense_chunk}")));
        }
        // 11 messages total, each ~1k chars

        let mut provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "Summary of prior work.".to_string(),
            stop: StopReason::EndTurn,
            input_tokens: 500,
            output_tokens: 10,
        }]);

        // With an 800-token threshold (a 1000-token window at 80%) and ~11k
        // chars at high token density, compaction should find a non-empty middle.
        let result = compact_messages(
            &msgs,
            &mut provider,
            "mock-1",
            uncapped(800),
            900, // simulate near-threshold input tokens
        )
        .await;

        let outcome = result.expect("no provider error").expect("should compact");
        // The summariser call's own usage is surfaced for billing/ledger.
        assert_eq!(outcome.usage.len(), 1, "one pass");
        assert_eq!(outcome.usage[0].input_tokens, 500);
        assert_eq!(outcome.usage[0].output_tokens, 10);
        assert_eq!(
            outcome.messages[0].role,
            Role::User,
            "first message must be user"
        );
        // The first message carries the summary, in its own block.
        let first_text = match &outcome.messages[0].content[1] {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text block"),
        };
        assert!(
            first_text.contains("Summary of prior work"),
            "summary text must appear in first message"
        );
        assert!(
            outcome.summarized_messages > 0,
            "summarized_messages must be > 0"
        );
    }

    /// A dense history `compact_messages` finds a middle in, driven through
    /// `reply` as the summariser's one scripted turn.
    async fn compact_with_summary_reply(
        content: Vec<ContentBlock>,
        reason: StopReason,
    ) -> Result<Option<CompactionOutcome>, CompactionError> {
        let dense_chunk = "x".repeat(1000);
        let mut msgs = vec![text_msg(Role::User, &format!("task: {dense_chunk}"))];
        for i in 0..5 {
            msgs.push(text_msg(
                Role::Assistant,
                &format!("assistant {i}: {dense_chunk}"),
            ));
            msgs.push(text_msg(Role::User, &format!("user {i}: {dense_chunk}")));
        }
        let mut provider = MockProvider::new(vec![ScriptedTurn::Reply {
            content,
            stop: Stop::synthetic(reason, "mock"),
            usage: Usage::default(),
        }]);
        compact_messages(&msgs, &mut provider, "mock-1", uncapped(800), 900).await
    }

    fn summary_text(text: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: text.to_string(),
        }]
    }

    #[tokio::test]
    async fn compact_messages_rejects_a_refused_summary() {
        let err = compact_with_summary_reply(summary_text("I cannot help"), StopReason::Refusal)
            .await
            .err()
            .expect("a refused summary must not replace history");
        assert!(
            err.to_string()
                .contains("compaction summary rejected: refused"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn compact_messages_rejects_a_truncated_summary() {
        let err = compact_with_summary_reply(summary_text("Summary cut o"), StopReason::MaxTokens)
            .await
            .err()
            .expect("a truncated summary must not replace history");
        assert!(
            err.to_string()
                .contains("compaction summary rejected: truncated"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn compact_messages_rejects_an_empty_summary() {
        let err = compact_with_summary_reply(vec![], StopReason::EndTurn)
            .await
            .err()
            .expect("an empty summary must not replace history");
        assert!(
            err.to_string()
                .contains("compaction summary rejected: empty summary"),
            "got: {err}"
        );

        // Text that is only whitespace has content for the classifier but
        // nothing to summarise with.
        let err = compact_with_summary_reply(summary_text("  \n "), StopReason::EndTurn)
            .await
            .err()
            .expect("a whitespace-only summary must not replace history");
        assert!(err.to_string().contains("empty summary"), "got: {err}");
    }

    #[tokio::test]
    async fn compact_messages_keeps_a_normal_summary() {
        let outcome =
            compact_with_summary_reply(summary_text("Summary of prior work."), StopReason::EndTurn)
                .await
                .expect("no provider error")
                .expect("should compact");
        assert!(outcome.summarized_messages > 0);
    }

    /// The summariser as Claude behaves: a history ending on an assistant
    /// message is a prefill, refused with a 400, and otherwise it answers the
    /// last user turn — a summary only when that turn asks for one, else a
    /// reply with nothing but thinking (no tools were declared to act with).
    struct AnswersTheLastTurn;

    #[async_trait]
    impl LlmProvider for AnswersTheLastTurn {
        async fn send(
            &mut self,
            req: &LlmRequest,
        ) -> Result<LlmResponse, rupu_providers::ProviderError> {
            let last = req.messages.last().expect("a non-empty history");
            if last.role == Role::Assistant {
                return Err(rupu_providers::ProviderError::Http(
                    "400: This model does not support assistant message prefill.".into(),
                ));
            }
            let asks_for_summary = matches!(
                last.content.last(),
                Some(ContentBlock::Text { text }) if text.contains("summarize")
            );
            let content = if asks_for_summary {
                summary_text("Read notes.txt; the pending request is to run date.")
            } else {
                vec![ContentBlock::Reasoning {
                    text: Some("The user wants me to run 'date' with bash.".into()),
                    provider: "anthropic".into(),
                    model: "claude-sonnet-4-6".into(),
                    raw: serde_json::json!({"type": "thinking"}),
                }]
            };
            Ok(LlmResponse {
                id: "msg".into(),
                model: req.model.clone(),
                content,
                stop: Stop::synthetic(StopReason::EndTurn, "anthropic"),
                usage: Usage::default(),
            })
        }

        async fn stream(
            &mut self,
            req: &LlmRequest,
            _on_event: &mut (dyn FnMut(StreamEvent) + Send),
        ) -> Result<LlmResponse, rupu_providers::ProviderError> {
            self.send(req).await
        }

        fn default_model(&self) -> &str {
            "claude-sonnet-4-6"
        }

        fn provider_id(&self) -> rupu_providers::ProviderId {
            rupu_providers::ProviderId::Anthropic
        }
    }

    fn tool_call(id: &str, command: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: "bash".into(),
                input: serde_json::json!({ "command": command }),
            }],
        }
    }

    fn tool_output(id: &str, output: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: output.into(),
                is_error: false,
            }],
        }
    }

    /// Two session turns that each called tools: the 10-message history
    /// `rupu session compact --window 8000` failed on.
    fn two_tool_turns() -> Vec<Message> {
        vec![
            text_msg(Role::User, "Read notes.txt, then count its bytes."),
            tool_call("c1", "cat notes.txt"),
            tool_output("c1", "the secret number is 42"),
            tool_call("c2", "wc -c notes.txt"),
            tool_output("c2", "24 notes.txt"),
            text_msg(
                Role::Assistant,
                "The secret number is 42; the file is 24 bytes.",
            ),
            text_msg(Role::User, "Now run date and tell me the year."),
            tool_call("c3", "date"),
            tool_output("c3", "Tue Oct 13 2026"),
            text_msg(Role::Assistant, "It is 2026."),
        ]
    }

    #[tokio::test]
    async fn compact_messages_summarises_a_history_ending_on_a_pending_request() {
        // The summarised slice ends on the user's "Now run date" (its tool
        // call stays verbatim with the recent pair). Asked only by the system
        // prompt, the model answered that request with nothing but thinking:
        // "compaction summary rejected: empty summary".
        let msgs = two_tool_turns();
        let outcome = compact_messages(
            &msgs,
            &mut AnswersTheLastTurn,
            "claude-sonnet-4-6",
            uncapped(6400),
            300,
        )
        .await
        .expect("a summary, not a rejection")
        .expect("should compact");
        let ContentBlock::Text { text } = &outcome.messages[0].content[1] else {
            panic!("expected a text block");
        };
        assert!(
            text.contains("the pending request is to run date"),
            "got: {text}"
        );
        assert_eq!(
            serde_json::to_value(&outcome.messages[1..]).unwrap(),
            serde_json::to_value(&msgs[7..]).unwrap()
        );
    }

    #[tokio::test]
    async fn compact_messages_summarises_a_history_ending_on_an_assistant_reply() {
        // A last turn with no tool call: the recent pair is its user prompt
        // and the reply, so the summarised slice ends on an assistant message
        // — a prefill, which current Claude models refuse with a 400.
        let mut msgs = two_tool_turns();
        msgs.push(text_msg(Role::User, "Thanks. Say bye."));
        msgs.push(text_msg(Role::Assistant, "bye"));
        let outcome = compact_messages(
            &msgs,
            &mut AnswersTheLastTurn,
            "claude-sonnet-4-6",
            uncapped(6400),
            300,
        )
        .await
        .expect("a summary, not a provider error")
        .expect("should compact");
        assert_eq!(outcome.summarized_messages, 9);
        assert_eq!(
            serde_json::to_value(&outcome.messages[1..]).unwrap(),
            serde_json::to_value(&msgs[10..]).unwrap()
        );
    }

    #[tokio::test]
    async fn compact_messages_sets_thinking_on_summary_request() {
        // The compaction summary request carries history that may contain
        // `ContentBlock::Reasoning` blocks, which get echoed back onto the
        // wire as `thinking` blocks by the Anthropic provider. Anthropic
        // requires a `thinking` config whenever thinking blocks appear in
        // assistant history, or the request 400s (this used to be `None`,
        // which was fine only on the OAuth path, where the provider injects
        // adaptive thinking regardless of the request's `thinking` field).
        let dense_chunk = "x".repeat(1000);
        let mut msgs = vec![text_msg(Role::User, &format!("task: {dense_chunk}"))];
        for i in 0..5 {
            msgs.push(text_msg(
                Role::Assistant,
                &format!("assistant {i}: {dense_chunk}"),
            ));
            msgs.push(text_msg(Role::User, &format!("user {i}: {dense_chunk}")));
        }

        let mut provider = CapturingMockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "Summary of prior work.".to_string(),
            stop: StopReason::EndTurn,
            input_tokens: 500,
            output_tokens: 10,
        }]);

        let result = compact_messages(&msgs, &mut provider, "mock-1", uncapped(800), 900).await;
        result.expect("no provider error").expect("should compact");

        let captured = provider.captured_requests();
        assert_eq!(captured.len(), 1, "expected exactly one summary request");
        assert_eq!(
            captured[0].thinking,
            Some(rupu_providers::model_tier::ThinkingLevel::Auto),
            "compaction summary request must set thinking so echoed reasoning \
             blocks in its history don't 400 on the api-key auth path"
        );
    }

    #[tokio::test]
    async fn compact_messages_opts_the_summary_request_out_of_prompt_caching() {
        // The summary request has its own system prompt and no tools, so no
        // later request ever reads the prefix it would cache — a cache write
        // there is a pure 1.25× surcharge. It must carry the per-request
        // opt-out, which the Anthropic client honours over its own flag.
        let dense_chunk = "y".repeat(1000);
        let mut msgs = vec![text_msg(Role::User, &format!("goal: {dense_chunk}"))];
        for i in 0..5 {
            msgs.push(text_msg(
                Role::Assistant,
                &format!("step {i}: {dense_chunk}"),
            ));
            msgs.push(text_msg(Role::User, &format!("note {i}: {dense_chunk}")));
        }

        let mut provider = CapturingMockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "Condensed notes.".to_string(),
            stop: StopReason::EndTurn,
            input_tokens: 400,
            output_tokens: 8,
        }]);

        compact_messages(&msgs, &mut provider, "mock-1", uncapped(800), 900)
            .await
            .expect("no provider error")
            .expect("should compact");

        let captured = provider.captured_requests();
        assert_eq!(captured.len(), 1, "expected exactly one summary request");
        assert!(
            captured[0].disable_prompt_cache,
            "compaction summary request must opt out of prompt caching"
        );
    }

    /// Refuses the first summary call with `CacheOptionsUnavailable` (the
    /// API turned down OpenAI's `prompt_cache_options`), then answers.
    struct RefusesCacheOptionsOnce {
        refused: bool,
        calls: usize,
    }

    #[async_trait]
    impl LlmProvider for RefusesCacheOptionsOnce {
        async fn send(
            &mut self,
            req: &LlmRequest,
        ) -> Result<LlmResponse, rupu_providers::ProviderError> {
            self.calls += 1;
            if !self.refused {
                self.refused = true;
                return Err(rupu_providers::ProviderError::CacheOptionsUnavailable {
                    message: "Unknown parameter: 'prompt_cache_options'.".into(),
                });
            }
            Ok(LlmResponse {
                id: "resp".into(),
                model: req.model.clone(),
                content: summary_text("Condensed notes."),
                stop: Stop::synthetic(StopReason::EndTurn, "openai-codex"),
                usage: Usage::default(),
            })
        }

        async fn stream(
            &mut self,
            req: &LlmRequest,
            _on_event: &mut (dyn FnMut(StreamEvent) + Send),
        ) -> Result<LlmResponse, rupu_providers::ProviderError> {
            self.send(req).await
        }

        fn default_model(&self) -> &str {
            "gpt-5.6-sol"
        }

        fn provider_id(&self) -> rupu_providers::ProviderId {
            rupu_providers::ProviderId::OpenaiCodex
        }
    }

    #[tokio::test]
    async fn compact_messages_retries_once_when_cache_options_are_refused() {
        let dense_chunk = "z".repeat(1000);
        let mut msgs = vec![text_msg(Role::User, &format!("goal: {dense_chunk}"))];
        for i in 0..5 {
            msgs.push(text_msg(
                Role::Assistant,
                &format!("step {i}: {dense_chunk}"),
            ));
            msgs.push(text_msg(Role::User, &format!("note {i}: {dense_chunk}")));
        }
        let mut provider = RefusesCacheOptionsOnce {
            refused: false,
            calls: 0,
        };
        let outcome = compact_messages(&msgs, &mut provider, "gpt-5.6-sol", uncapped(800), 900)
            .await
            .expect("the retry answers")
            .expect("should compact");
        assert_eq!(provider.calls, 2, "one refusal, one retry");
        assert_eq!(outcome.usage.len(), 1, "only the retry was billed");
        assert!(
            matches!(
                outcome.notices.as_slice(),
                [Event::Notice { kind, .. }] if kind == "prompt_cache_options_disabled"
            ),
            "{:?}",
            outcome.notices
        );
    }

    /// `[task, then `n` alternating 5,000-char messages]`; the task is
    /// `task_chars` long.
    fn sized_history(task_chars: usize, n: usize) -> Vec<Message> {
        let mut msgs = vec![text_msg(Role::User, &"t".repeat(task_chars))];
        for i in 0..n {
            let role = if i % 2 == 0 {
                Role::Assistant
            } else {
                Role::User
            };
            msgs.push(text_msg(role, &"x".repeat(5_000)));
        }
        msgs
    }

    /// The task message and the summary (up to 8,192 tokens) survive
    /// compaction outside the "recent" slice, so the recent budget is net of
    /// them: with a 30K-token task at a 50K threshold, the compacted history
    /// (task + summary + recent) must land under the threshold — a
    /// `threshold / 2` recent budget alone would put it at ~63K and compact
    /// again on the next turn.
    #[tokio::test]
    async fn compaction_budget_is_net_of_the_task_and_the_summary() {
        let msgs = sized_history(30_000, 10); // 80,000 chars
        let mut provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "Summary.".into(),
            stop: StopReason::EndTurn,
            input_tokens: 10,
            output_tokens: 2,
        }]);
        // 80,000 billed tokens over 80,000 chars: one token per char.
        let outcome = compact_messages(&msgs, &mut provider, "mock-1", uncapped(50_000), 80_000)
            .await
            .expect("no provider error")
            .expect("compacts");
        let recent: usize = outcome.messages[1..].iter().map(message_chars).sum();
        assert!(
            30_000 + 8_192 + recent < 50_000,
            "task 30,000 + summary 8,192 + recent {recent} must stay under 50,000"
        );
    }

    /// A task larger than half the history used to make compaction a silent
    /// no-op while over threshold (everything after the task fit the gross
    /// budget, so there was no middle). With the budget net of the task it
    /// degrades to keeping the minimum two messages — it still compacts.
    #[tokio::test]
    async fn a_task_larger_than_half_the_history_still_compacts() {
        let msgs = sized_history(30_000, 4); // 50,000 chars
        let mut provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "Summary.".into(),
            stop: StopReason::EndTurn,
            input_tokens: 10,
            output_tokens: 2,
        }]);
        let outcome = compact_messages(&msgs, &mut provider, "mock-1", uncapped(50_000), 50_000)
            .await
            .expect("no provider error")
            .expect("a large task must not turn compaction into a no-op");
        assert_eq!(outcome.summarized_messages, 2);
        assert_eq!(outcome.messages.len(), 3, "task+summary, then the last two");
    }

    /// A task that, with the two messages always kept, is already over the
    /// threshold can never compact under it: refused before any summariser
    /// call is billed, instead of installing a history that compacts again
    /// on the next turn.
    #[tokio::test]
    async fn a_task_over_the_threshold_is_refused_before_any_call() {
        let msgs = sized_history(60_000, 4); // 80,000 chars
        let mut provider = CapturingMockProvider::new(vec![]);
        let err = compact_messages(&msgs, &mut provider, "mock-1", uncapped(50_000), 80_000)
            .await
            .err()
            .expect("the compacted history could not fit");
        assert!(matches!(err, CompactionError::Unfit { .. }), "got: {err}");
        assert!(err.billed_usage().is_empty());
        assert!(provider.captured_requests().is_empty(), "nothing was sent");
    }

    #[tokio::test]
    async fn compact_messages_returns_none_for_tiny_history() {
        let msgs = vec![
            text_msg(Role::User, "task"),
            text_msg(Role::Assistant, "done"),
        ];

        let mut provider = MockProvider::new(vec![]);

        let result = compact_messages(&msgs, &mut provider, "mock-1", uncapped(800_000), 100).await;

        assert!(
            result.expect("no error").is_none(),
            "2-message history should return None"
        );
    }

    /// `n` scripted summaries, `summary 1` … `summary n`.
    fn summaries(n: usize) -> Vec<ScriptedTurn> {
        (1..=n)
            .map(|i| ScriptedTurn::AssistantText {
                text: format!("summary {i}"),
                stop: StopReason::EndTurn,
                input_tokens: 1_000 * i as u32,
                output_tokens: 10,
            })
            .collect()
    }

    /// A request's estimated input tokens at one token per char — what the
    /// tests below bill (their `last_input_tokens` is the history's chars).
    fn request_tokens(req: &LlmRequest) -> u64 {
        summary_request_tokens(&req.messages, 1.0)
    }

    fn history_tokens(msgs: &[Message]) -> u64 {
        msgs.iter().map(message_chars).sum::<usize>() as u64
    }

    fn first_texts(m: &Message) -> Vec<String> {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// The regression: a 361K-token history, compaction triggered at 150K
    /// with a 250K summary input cap. The summariser request used to carry
    /// the task and the whole middle (~296K). Now every request stays under
    /// the cap, the middle is summarised in passes, and the compacted
    /// history lands under the threshold.
    #[tokio::test]
    async fn the_summary_input_is_capped_and_summarised_in_passes() {
        let msgs = sized_history(1_000, 72); // 361,000 chars
        let mut provider = CapturingMockProvider::new(summaries(8));
        let budget = CompactionBudget {
            threshold: 150_000,
            summary_input_cap: 250_000,
        };
        let outcome = compact_messages(&msgs, &mut provider, "mock-1", budget, 361_000)
            .await
            .expect("no error")
            .expect("compacts");
        let sent = provider.captured_requests();
        assert!(sent.len() >= 2, "summarised in passes, got {}", sent.len());
        for (i, req) in sent.iter().enumerate() {
            assert!(
                request_tokens(req) <= 250_000,
                "pass {} carried ~{} tokens",
                i + 1,
                request_tokens(req)
            );
        }
        assert_eq!(outcome.usage.len(), sent.len(), "every pass is billed");
        assert!(history_tokens(&outcome.messages) < 150_000);
        // The last pass carried the previous one's summary as its checkpoint,
        // and its own summary is the one installed.
        let checkpoint = first_texts(&sent[1].messages[0]).join("\n");
        assert!(checkpoint.contains(&format!("{CHECKPOINT_PREFIX}summary 1")));
        let first = first_texts(&outcome.messages[0]);
        assert!(first[1].contains(&format!("summary {}", sent.len())));
    }

    /// A request the cap holds exactly is sent in one pass; one token less
    /// and it takes two.
    #[tokio::test]
    async fn a_request_exactly_at_the_cap_is_sent_in_one_pass() {
        // 51,000 chars. Probe what the single request carries.
        let msgs = sized_history(1_000, 10);
        let mut probe = CapturingMockProvider::new(summaries(1));
        let uncapped_budget = uncapped(100_000);
        compact_messages(&msgs, &mut probe, "mock-1", uncapped_budget, 51_000)
            .await
            .expect("no error")
            .expect("compacts");
        let single = request_tokens(&probe.captured_requests()[0]);

        let mut at_cap = CapturingMockProvider::new(summaries(1));
        let budget = CompactionBudget {
            threshold: 100_000,
            summary_input_cap: single,
        };
        compact_messages(&msgs, &mut at_cap, "mock-1", budget, 51_000)
            .await
            .expect("no error")
            .expect("compacts");
        assert_eq!(at_cap.captured_requests().len(), 1);

        let mut under = CapturingMockProvider::new(summaries(2));
        let budget = CompactionBudget {
            threshold: 100_000,
            summary_input_cap: single - 1,
        };
        compact_messages(&msgs, &mut under, "mock-1", budget, 51_000)
            .await
            .expect("no error")
            .expect("compacts");
        let sent = under.captured_requests();
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().all(|r| request_tokens(r) < single));
    }

    /// After a context-overflow rejection the history is over the input
    /// limit itself. The summariser request used to carry nearly all of it,
    /// so it overflowed too and the run failed; with the cap at the
    /// threshold every request fits the window, and the history compacts.
    #[tokio::test]
    async fn a_history_over_the_input_limit_compacts() {
        let input_limit = 200_000;
        let limits = rupu_providers::model_limits::ModelLimits::unknown()
            .with_input(input_limit)
            .with_percent(75);
        let threshold = limits.compact_threshold().expect("a threshold");
        let msgs = sized_history(1_000, 72); // 361,000 chars, over the limit
        let mut provider = CapturingMockProvider::new(summaries(8));
        let budget = CompactionBudget::new(threshold, CompactionCaps::default());
        assert_eq!(budget.summary_input_cap, threshold);
        let outcome = compact_messages(&msgs, &mut provider, "mock-1", budget, 361_000)
            .await
            .expect("no error")
            .expect("compacts");
        let sent = provider.captured_requests();
        assert!(sent.len() >= 2);
        assert!(sent
            .iter()
            .all(|r| request_tokens(r) <= threshold && request_tokens(r) < input_limit as u64));
        assert!(history_tokens(&outcome.messages) < threshold);
    }

    #[test]
    fn the_budget_cap_is_the_lowest_of_the_threshold_and_the_caps() {
        let caps = |max, tier| CompactionCaps {
            summary_input_max_tokens: max,
            price_tier_boundary: tier,
        };
        assert_eq!(
            CompactionBudget::new(150_000, caps(None, None)).summary_input_cap,
            150_000
        );
        assert_eq!(
            CompactionBudget::new(150_000, caps(Some(100_000), None)).summary_input_cap,
            100_000
        );
        assert_eq!(
            CompactionBudget::new(150_000, caps(Some(300_000), Some(128_000))).summary_input_cap,
            128_000
        );
        assert_eq!(
            CompactionBudget::new(150_000, caps(Some(0), None)).summary_input_cap,
            150_000,
            "a zero cap is unset"
        );
    }

    /// The summary is its own block in the first message: a second
    /// compaction replaces it (its summary covers the first one, which it
    /// was given) instead of stacking a new summary on the old one.
    #[tokio::test]
    async fn consecutive_compactions_keep_one_summary_in_the_first_message() {
        let task = "t".repeat(1_000);
        let mut msgs = sized_history(1_000, 20);
        let mut provider = MockProvider::new(summaries(2));
        let budget = uncapped(40_000);
        let chars = history_tokens(&msgs) as u32;
        let first = compact_messages(&msgs, &mut provider, "mock-1", budget, chars)
            .await
            .expect("no error")
            .expect("compacts");
        msgs = first.messages;
        assert_eq!(
            first_texts(&msgs[0]),
            [task.clone(), summary_block("summary 1")]
        );
        for i in 0..20 {
            let role = if msgs.last().map(|m| m.role.clone()) == Some(Role::User) {
                Role::Assistant
            } else {
                Role::User
            };
            msgs.push(text_msg(role, &format!("{i} {}", "y".repeat(5_000))));
        }
        let chars = history_tokens(&msgs) as u32;
        let second = compact_messages(&msgs, &mut provider, "mock-1", budget, chars)
            .await
            .expect("no error")
            .expect("compacts again");
        assert_eq!(
            first_texts(&second.messages[0]),
            [task, summary_block("summary 2")],
            "one summary, the latest"
        );
    }

    /// A history compacted before the summary had its own block carries it
    /// in the task block, after the old heading: only the task is kept.
    #[tokio::test]
    async fn a_legacy_summary_in_the_task_block_is_dropped() {
        let mut msgs = sized_history(0, 20);
        msgs[0] = text_msg(
            Role::User,
            "the task\n\n## Summary of prior work\nOLD SUMMARY",
        );
        let mut provider = CapturingMockProvider::new(summaries(1));
        let chars = history_tokens(&msgs) as u32;
        let outcome = compact_messages(&msgs, &mut provider, "mock-1", uncapped(40_000), chars)
            .await
            .expect("no error")
            .expect("compacts");
        assert_eq!(
            first_texts(&outcome.messages[0]),
            ["the task".to_string(), summary_block("summary 1")]
        );
        // The old summary was given to the summariser, so the new one covers it.
        let sent = provider.captured_requests();
        assert!(first_texts(&sent[0].messages[0])[0].contains("OLD SUMMARY"));
    }

    /// With no task text the summary is the first block; the next
    /// compaction still replaces it rather than keeping it as task text.
    #[test]
    fn a_summary_first_block_is_not_task_text() {
        let rebuilt = rebuild_compacted("", "old", vec![]);
        assert_eq!(first_texts(&rebuilt[0]), [summary_block("old")]);
        assert_eq!(task_text_of(&rebuilt[0]), "");
        let mut first = text_msg(Role::User, "<prior-work-summary> is how my notes start");
        first.content.push(ContentBlock::Text {
            text: summary_block("s"),
        });
        assert_eq!(
            task_text_of(&first),
            "<prior-work-summary> is how my notes start",
            "an operator prompt that only starts like the marker is task text"
        );
    }

    /// `n` tool round trips of `size` chars each, after a task.
    fn tool_history(n: usize, size: usize) -> Vec<Message> {
        let mut msgs = vec![text_msg(Role::User, "investigate")];
        for i in 0..n {
            msgs.push(tool_call(&format!("c{i}"), &"q".repeat(size / 2)));
            msgs.push(tool_output(&format!("c{i}"), &"r".repeat(size / 2)));
        }
        msgs.push(text_msg(Role::Assistant, "done"));
        msgs
    }

    /// Every tool call a request carries has its result right after it, and
    /// every result its call right before it — whatever the pass.
    fn assert_tool_pairs_whole(req: &LlmRequest) {
        for (i, m) in req.messages.iter().enumerate() {
            for b in &m.content {
                if let ContentBlock::ToolUse { id, .. } = b {
                    let next = req.messages.get(i + 1).expect("a result after a call");
                    assert!(
                        next.content.iter().any(|b| matches!(
                            b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id
                        )),
                        "call {id} without its result"
                    );
                }
                if let ContentBlock::ToolResult { tool_use_id, .. } = b {
                    let prev = &req.messages[i.checked_sub(1).expect("a call before a result")];
                    assert!(
                        prev.content.iter().any(|b| matches!(
                            b, ContentBlock::ToolUse { id, .. } if id == tool_use_id
                        )),
                        "result {tool_use_id} without its call"
                    );
                }
            }
        }
        // Roles alternate, starting with the task's user turn and ending
        // with the instruction's.
        assert_eq!(req.messages[0].role, Role::User);
        assert_eq!(req.messages.last().unwrap().role, Role::User);
        for w in req.messages.windows(2) {
            assert_ne!(w[0].role, w[1].role, "roles alternate");
        }
    }

    #[tokio::test]
    async fn passes_never_split_a_tool_call_from_its_result() {
        let msgs = tool_history(30, 6_000);
        let mut provider = CapturingMockProvider::new(summaries(8));
        let budget = CompactionBudget {
            threshold: 100_000,
            summary_input_cap: 40_000,
        };
        let chars = history_tokens(&msgs) as u32;
        compact_messages(&msgs, &mut provider, "mock-1", budget, chars)
            .await
            .expect("no error")
            .expect("compacts");
        let sent = provider.captured_requests();
        assert!(sent.len() >= 2, "passes: {}", sent.len());
        for req in &sent {
            assert!(request_tokens(req) <= 40_000);
            assert_tool_pairs_whole(req);
        }
    }

    /// A pass that fails after an earlier one was billed keeps the history
    /// and hands back the billed pass's usage.
    #[tokio::test]
    async fn a_failed_middle_pass_keeps_the_history_and_reports_what_was_billed() {
        let msgs = sized_history(1_000, 72);
        let budget = CompactionBudget::new(150_000, CompactionCaps::default());

        let mut turns = summaries(1);
        turns.push(ScriptedTurn::ProviderError("overloaded".into()));
        let mut provider = MockProvider::new(turns);
        let err = compact_messages(&msgs, &mut provider, "mock-1", budget, 361_000)
            .await
            .err()
            .expect("the second pass failed");
        assert!(
            matches!(err, CompactionError::PassFailed { pass: 2, .. }),
            "got: {err}"
        );
        assert_eq!(err.billed_usage().len(), 1);
        assert_eq!(err.billed_usage()[0].input_tokens, 1_000);

        let mut turns = summaries(1);
        turns.push(ScriptedTurn::Reply {
            content: summary_text("I cannot help"),
            stop: Stop::synthetic(StopReason::Refusal, "mock"),
            usage: Usage {
                input_tokens: 77,
                ..Usage::default()
            },
        });
        let mut provider = MockProvider::new(turns);
        let err = compact_messages(&msgs, &mut provider, "mock-1", budget, 361_000)
            .await
            .err()
            .expect("the second pass was refused");
        assert!(err.to_string().contains("summary pass 2"), "got: {err}");
        let billed: Vec<u32> = err.billed_usage().iter().map(|u| u.input_tokens).collect();
        assert_eq!(billed, [1_000, 77], "both passes were billed");
    }

    /// The agent loop records every billed pass of a compaction that failed
    /// part-way, one usage event each, and keeps the history.
    #[tokio::test]
    async fn compact_context_records_every_billed_pass_of_a_failed_compaction() {
        let tmp_dir = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp_dir.path().join("run_passes.jsonl");
        let mut turns = summaries(2);
        turns.push(ScriptedTurn::ProviderError("overloaded".into()));
        let mut opts = Run::new(compaction_test_opts(
            MockProvider::new(turns),
            tmp_dir.path(),
            &transcript_path,
        ));
        // 1,000,000 × 75%; `[compaction]` caps the summary input at 100K.
        opts.recovery.compaction.summary_input_max_tokens = Some(100_000);
        let mut messages = sized_history(1_000, 140); // 701,000 chars
        let before = serde_json::to_value(&messages).unwrap();
        let mut writer = JsonlWriter::create(&transcript_path).expect("writer");
        let compacted = compact_context(
            &mut messages,
            &mut opts,
            "run_passes",
            1,
            &mut writer,
            701_000,
        )
        .await;
        writer.flush().expect("flush");
        assert!(!compacted);
        assert_eq!(serde_json::to_value(&messages).unwrap(), before);
        let billed: Vec<u32> = rupu_transcript::JsonlReader::iter(&transcript_path)
            .expect("reader")
            .filter_map(Result::ok)
            .filter_map(|e| match e {
                Event::Usage {
                    input_tokens,
                    purpose,
                    ..
                } if purpose.as_deref() == Some("compaction") => Some(input_tokens),
                _ => None,
            })
            .collect();
        assert_eq!(billed, [1_000, 2_000], "one usage event per billed pass");
    }

    /// A single message larger than the room a request has is shortened in
    /// that request only, marked; the history keeps it whole.
    #[tokio::test]
    async fn a_message_larger_than_the_cap_is_truncated_in_the_request_only() {
        let mut msgs = sized_history(1_000, 12);
        msgs[1] = text_msg(Role::Assistant, &"h".repeat(60_000));
        let mut provider = CapturingMockProvider::new(summaries(8));
        let budget = CompactionBudget {
            threshold: 100_000,
            summary_input_cap: 20_000,
        };
        let chars = history_tokens(&msgs) as u32;
        let outcome = compact_messages(&msgs, &mut provider, "mock-1", budget, chars)
            .await
            .expect("no error")
            .expect("compacts");
        let sent = provider.captured_requests();
        assert!(sent.iter().all(|r| request_tokens(r) <= 20_000));
        let first_pass = serde_json::to_string(&sent[0].messages).unwrap();
        assert!(first_pass.contains(SUMMARY_TRUNCATION_MARKER));
        assert_eq!(message_chars(&msgs[1]), 60_000, "the history is not edited");
        assert!(outcome.summarized_messages > 0);
    }

    /// A history that would need more passes than allowed is refused before
    /// any call is billed.
    #[tokio::test]
    async fn a_history_needing_too_many_passes_is_refused_before_any_call() {
        let msgs = sized_history(1_000, 72);
        let mut provider = CapturingMockProvider::new(summaries(8));
        let budget = CompactionBudget {
            threshold: 150_000,
            summary_input_cap: 20_000,
        };
        let err = compact_messages(&msgs, &mut provider, "mock-1", budget, 361_000)
            .await
            .err()
            .expect("too many passes");
        assert!(matches!(err, CompactionError::Unfit { .. }), "got: {err}");
        assert!(provider.captured_requests().is_empty());
    }
}

// ---------------------------------------------------------------------------
// Cooperative pause tests (T2). Exercise the pause token at both safe
// boundaries: mid-stream (drop the partial) and after a running tool finishes.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod pause_tests {
    use super::*;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    /// Provider whose `stream` emits one partial delta then blocks for a long
    /// time. The pause `select!` cancels the in-flight stream, so the full
    /// response is never produced and no assistant message is committed.
    struct SlowStreamProvider;

    #[async_trait]
    impl LlmProvider for SlowStreamProvider {
        async fn send(
            &mut self,
            _req: &LlmRequest,
        ) -> Result<LlmResponse, rupu_providers::ProviderError> {
            Ok(LlmResponse {
                id: "slow".into(),
                model: "mock-1".into(),
                content: vec![ContentBlock::Text {
                    text: "unused".into(),
                }],
                stop: Stop::synthetic(StopReason::EndTurn, "mock"),
                usage: Usage::default(),
            })
        }

        async fn stream(
            &mut self,
            _req: &LlmRequest,
            on_event: &mut (dyn FnMut(StreamEvent) + Send),
        ) -> Result<LlmResponse, rupu_providers::ProviderError> {
            // Simulate the model emitting some text, then a long generation
            // that the pause `select!` will cancel before it completes.
            on_event(StreamEvent::TextDelta(
                "partial answer that must be dropped".into(),
            ));
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(LlmResponse {
                id: "slow".into(),
                model: "mock-1".into(),
                content: vec![ContentBlock::Text {
                    text: "the full answer".into(),
                }],
                stop: Stop::synthetic(StopReason::EndTurn, "mock"),
                usage: Usage::default(),
            })
        }

        fn default_model(&self) -> &str {
            "mock-1"
        }

        fn provider_id(&self) -> rupu_providers::ProviderId {
            rupu_providers::ProviderId::Anthropic
        }
    }

    pub(super) fn opts_for(
        provider: Box<dyn LlmProvider>,
        pause: Option<CancellationToken>,
        workspace: &std::path::Path,
        transcript_path: PathBuf,
        initial_messages: Vec<Message>,
        user_message: &str,
    ) -> AgentRunOpts {
        crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn {
                    project_notes: None,
                    message: user_message.into(),
                    initial_messages,
                    seed_source: None,
                    turn_index_offset: 0,
                    loaded_skills: Vec::new(),
                    operator_loads: Vec::new(),
                    missing_skills: Vec::new(),
                    unseen_messages: Vec::new(),
                    continue_prompt: None,
                },
                provider,
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(workspace);
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_pause_test".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = workspace.to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: false,
                    suppress_stdout: true,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause,
                collectors: Vec::new(),
                transcript_path,
            },
            None,
            &Vec::new(),
        )
        .expect("grant")
    }

    #[tokio::test]
    async fn pause_during_stream_stops_and_drops_partial_text() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");

        let token = CancellationToken::new();
        let token2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token2.cancel();
        });

        let opts = opts_for(
            Box::new(SlowStreamProvider),
            Some(token),
            tmp.path(),
            transcript_path.clone(),
            Vec::new(),
            "hi",
        );
        let result = run_agent(opts).await.expect("paused run returns Ok result");

        assert!(result.paused, "run must report a paused outcome");
        // Only the seed user message survives — no partial assistant message.
        assert_eq!(
            result.final_messages.len(),
            1,
            "no assistant message should be committed on a paused stream"
        );
        assert_eq!(result.final_messages[0].role, Role::User);

        // The transcript must not carry a committed AssistantMessage; the
        // streamed deltas are UI-only and the message is never finalized.
        let body = std::fs::read_to_string(&transcript_path).expect("read transcript");
        let has_assistant_msg = body
            .lines()
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .any(|e| matches!(e, Event::AssistantMessage { .. }));
        assert!(
            !has_assistant_msg,
            "a paused partial stream must not persist an assistant message"
        );
    }

    #[tokio::test]
    async fn pause_during_tool_lets_it_finish_and_records_result() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");

        let token = CancellationToken::new();
        let token2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token2.cancel();
        });

        // Turn 0 asks for a bash tool that sleeps; pause fires while it runs.
        // Turn 1 would be a final answer but must NOT be reached.
        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "call_sleep".into(),
                tool_name: "bash".into(),
                tool_input: serde_json::json!({ "command": "sleep 0.3" }),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantText {
                text: "should not be reached".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);

        let opts = opts_for(
            Box::new(provider),
            Some(token),
            tmp.path(),
            transcript_path.clone(),
            Vec::new(),
            "run the tool",
        );
        let result = run_agent(opts).await.expect("paused run returns Ok result");

        assert!(result.paused, "run must report a paused outcome");

        let events: Vec<Event> = std::fs::read_to_string(&transcript_path)
            .expect("read transcript")
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let tool_calls = events
            .iter()
            .filter(|e| matches!(e, Event::ToolCall { .. }))
            .count();
        let tool_results = events
            .iter()
            .filter(|e| matches!(e, Event::ToolResult { .. }))
            .count();
        assert_eq!(tool_calls, 1, "exactly one tool call was issued");
        assert_eq!(
            tool_results, 1,
            "the mid-flight tool must finish and record its result before pausing"
        );

        // The tool_result is appended to the message history (no dangling
        // tool_call without a matching result).
        let has_tool_result = result.final_messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        });
        assert!(
            has_tool_result,
            "the recorded tool result must be present in the persisted messages"
        );
    }

    #[tokio::test]
    async fn resume_continues_from_transcript() {
        let tmp = tempfile::tempdir().expect("tmpdir");

        // Phase 1: pause during a running tool to produce a persisted transcript.
        let t1 = tmp.path().join("run1.jsonl");
        let token = CancellationToken::new();
        let token2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token2.cancel();
        });
        let provider1 = MockProvider::new(vec![ScriptedTurn::AssistantToolUse {
            text: None,
            tool_id: "call_sleep".into(),
            tool_name: "bash".into(),
            tool_input: serde_json::json!({ "command": "sleep 0.3" }),
            stop: StopReason::ToolUse,
        }]);
        let opts1 = opts_for(
            Box::new(provider1),
            Some(token),
            tmp.path(),
            t1,
            Vec::new(),
            "start",
        );
        let paused = run_agent(opts1).await.expect("first run pauses");
        assert!(paused.paused, "first run must be paused");
        let seed = paused.final_messages;

        // Phase 2: resume, seeded with the persisted transcript. A fresh
        // provider request must be issued and the run must complete.
        let t2 = tmp.path().join("run2.jsonl");
        let provider2 = CapturingMockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "final answer".into(),
            stop: StopReason::EndTurn,
            input_tokens: 1,
            output_tokens: 1,
        }]);
        let captured = provider2.captured.clone();
        let opts2 = opts_for(Box::new(provider2), None, tmp.path(), t2, seed, "continue");
        let result = run_agent(opts2).await.expect("resume completes");

        assert_eq!(result.status, RunStatus::Ok, "resumed run completes Ok");
        assert!(!result.paused, "resumed run is not paused");
        assert_eq!(
            captured.lock().unwrap().len(),
            1,
            "resume must issue exactly one fresh provider request"
        );
    }

    #[tokio::test]
    async fn empty_user_message_seeds_transcript_without_appending() {
        // Seed-only contract: when `user_message` is empty, `run_agent` must
        // NOT append a fresh user turn — the caller (the orchestrator resuming a
        // tool-boundary pause) has supplied a complete, ready-to-send seed via
        // `initial_messages`. The outbound request messages must equal the seed
        // exactly. A tool-boundary seed ends in a `tool_result` paired with the
        // preceding assistant `tool_use`; an extra user turn (or, worse, a
        // flattened tool_result) would strand that tool_use and trigger a
        // provider 400.
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");

        let seed = vec![
            Message::user("do work"),
            Message {
                role: rupu_providers::types::Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "toolu_1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({ "path": "x" }),
                }],
            },
            Message::tool_result("toolu_1", "contents", false),
        ];

        let provider = CapturingMockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "final".into(),
            stop: StopReason::EndTurn,
            input_tokens: 1,
            output_tokens: 1,
        }]);
        let captured = provider.captured.clone();
        let opts = opts_for(
            Box::new(provider),
            None,
            tmp.path(),
            transcript_path,
            seed.clone(),
            "", // empty → seed-only, no appended user turn
        );
        let result = run_agent(opts).await.expect("run completes");
        assert_eq!(result.status, RunStatus::Ok);

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1, "exactly one fresh provider request");
        let msgs = &reqs[0].messages;
        assert_eq!(
            msgs.len(),
            seed.len(),
            "request messages must equal the seed (no appended user turn)"
        );
        // Roles match position-for-position and the trailing tool_result is
        // preserved as a ToolResult block (not flattened / not doubled).
        for (got, want) in msgs.iter().zip(seed.iter()) {
            assert_eq!(got.role, want.role);
        }
        let last_is_tool_result = msgs
            .last()
            .unwrap()
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "toolu_1"));
        assert!(
            last_is_tool_result,
            "trailing tool_result must survive intact, got {:?}",
            msgs.last().unwrap().content
        );
    }

    #[tokio::test]
    async fn no_pause_token_behaves_exactly_as_today() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");

        let provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "done".into(),
            stop: StopReason::EndTurn,
            input_tokens: 1,
            output_tokens: 1,
        }]);
        let opts = opts_for(
            Box::new(provider),
            None,
            tmp.path(),
            transcript_path,
            Vec::new(),
            "hi",
        );
        let result = run_agent(opts).await.expect("run completes");

        assert_eq!(result.status, RunStatus::Ok);
        assert!(!result.paused, "a None pause token never pauses");
        assert_eq!(result.turns, 1);
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;

    fn reasoning(text: &str) -> ContentBlock {
        ContentBlock::Reasoning {
            text: Some(text.to_string()),
            provider: "anthropic".into(),
            model: "mock-1".into(),
            raw: serde_json::json!({
                "type": "thinking",
                "thinking": text,
                "signature": "sig-test",
            }),
        }
    }

    pub(crate) fn opts_for(
        provider: Box<dyn LlmProvider>,
        workspace: &std::path::Path,
        transcript_path: PathBuf,
    ) -> AgentRunOpts {
        crate::grant::with_grant(
            AgentRunOpts {
                system_prompt: "test".into(),
                prompt: crate::UserTurn::new("test prompt"),
                provider,
                limits: rupu_providers::model_limits::ModelLimits::unknown(),
                recovery: Default::default(),
                permission: rupu_tools::PermissionPolicy::bypass(),
                grant: Default::default(),
                alias_scope: Default::default(),
                tool_context: {
                    let mut tc = rupu_tools::ToolContext::in_workspace(workspace);
                    tc.identity = std::sync::Arc::new(rupu_tools::RunIdentity {
                        agent: "test-agent".into(),
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        run_id: "run_reasoning_test".into(),
                        step_id: Some("s1".into()),
                        ..Default::default()
                    });
                    tc.workspace.id = "ws_test".into();
                    tc.workspace.path = workspace.to_path_buf();
                    tc
                },
                pins: Default::default(),
                concerns: None,
                max_turns: 5,
                stream: crate::StreamOpts {
                    no_stream: true,
                    suppress_stdout: true,
                    on_stream_event: None,
                },
                hooks: Default::default(),
                pause: None,
                collectors: Vec::new(),
                transcript_path,
            },
            None,
            &Vec::new(),
        )
        .expect("grant")
    }

    /// Every `AssistantMessage` the real run wrote, in transcript order, as
    /// `(content, thinking)`. Reads the on-disk JSONL `run_agent` produced —
    /// no re-derivation of production logic.
    fn assistant_messages(path: &std::path::Path) -> Vec<(String, Option<String>)> {
        let body = std::fs::read_to_string(path).expect("read transcript");
        body.lines()
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .filter_map(|e| match e {
                Event::AssistantMessage { content, thinking } => Some((content, thinking)),
                _ => None,
            })
            .collect()
    }

    /// Collect (type-tag, data) pairs from the transcript for order assertions.
    fn event_tags(path: &std::path::Path) -> Vec<String> {
        rupu_transcript::JsonlReader::iter(path)
            .expect("open transcript")
            .filter_map(Result::ok)
            .map(|e| {
                let v = serde_json::to_value(&e).unwrap();
                v["type"].as_str().unwrap().to_string()
            })
            .collect()
    }

    #[tokio::test]
    async fn active_tool_call_is_readable_before_result_and_stop() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("run.jsonl");
        let marker = tmp.path().join("started");
        let cancel = tokio_util::sync::CancellationToken::new();
        let requested = cancel.clone();
        let observed_transcript = transcript.clone();
        let observer = tokio::spawn(async move {
            let started = tokio::time::timeout(Duration::from_secs(5), async {
                while !marker.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            // Read before cancellation, while the real command is held. Always
            // cancel even if the regression fails, so the fixture cleans up.
            let recorded = std::fs::read_to_string(observed_transcript);
            requested.cancel();
            started.expect("actual command reached its marker");
            recorded.expect("read active transcript")
        });
        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantBlocks {
                content: vec![
                    ContentBlock::Text {
                        text: "Running the bounded check.".into(),
                    },
                    ContentBlock::ToolUse {
                        id: "active_command".into(),
                        name: "bash".into(),
                        input: serde_json::json!({"command":"printf started > started; sleep 20"}),
                    },
                ],
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::Panic("must not infer after Stop".into()),
        ]);
        let mut opts = opts_for(Box::new(provider), tmp.path(), transcript.clone());
        opts.tool_context.services.active_run_cancel = Some(cancel);
        let result = tokio::time::timeout(Duration::from_secs(7), run_agent(opts))
            .await
            .expect("bounded Stop")
            .unwrap();
        let active: Vec<Event> = observer
            .await
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(active.iter().any(|event| matches!(event,
            Event::AssistantMessage { content, .. } if content == "Running the bounded check.")));
        assert!(active.iter().any(|event| matches!(event,
            Event::ToolCall { call_id, tool, input } if call_id == "active_command"
                && tool == "bash" && input["command"] == "printf started > started; sleep 20")));
        assert!(
            !active
                .iter()
                .any(|event| matches!(event, Event::ToolResult { .. } | Event::RunComplete { .. })),
            "no outcome is invented while running"
        );
        assert_eq!(result.status, RunStatus::Aborted);
        let terminal: Vec<Event> = std::fs::read_to_string(transcript)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            terminal
                .iter()
                .filter(|event| matches!(event,
            Event::ToolCall { call_id, .. } if call_id == "active_command"))
                .count(),
            1
        );
        assert!(terminal.iter().any(|event| matches!(event,
            Event::ToolResult { call_id, structured: Some(value), .. }
                if call_id == "active_command" && value["schema"] == "tool.interruption.v1"
                && value["state"] == "interrupted")));
    }

    #[tokio::test]
    async fn thinking_is_a_first_class_event_in_block_order() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");
        let provider = MockProvider::new(vec![ScriptedTurn::AssistantBlocks {
            content: vec![
                reasoning("thought"),
                ContentBlock::Text {
                    text: "answer".into(),
                },
            ],
            stop: StopReason::EndTurn,
        }]);
        let opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        run_agent(opts).await.expect("run completes");

        let tags = event_tags(&transcript_path);
        let thinking_idx = tags
            .iter()
            .position(|t| t == "thinking")
            .expect("thinking event");
        let msg_idx = tags
            .iter()
            .position(|t| t == "assistant_message")
            .expect("assistant_message");
        assert!(
            thinking_idx < msg_idx,
            "thinking must precede the text it motivated: {tags:?}"
        );
        // v2 writer never populates the legacy field.
        for ev in rupu_transcript::JsonlReader::iter(&transcript_path)
            .unwrap()
            .filter_map(Result::ok)
        {
            if let rupu_transcript::Event::AssistantMessage { thinking, .. } = ev {
                assert!(thinking.is_none(), "legacy thinking field must stay None");
            }
        }
    }

    #[tokio::test]
    async fn tool_only_turn_records_thinking_before_the_tool_call() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");
        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantBlocks {
                content: vec![
                    reasoning("pick a tool"),
                    ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "no_such_tool".into(),
                        input: serde_json::json!({}),
                    },
                ],
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantBlocks {
                content: vec![ContentBlock::Text {
                    text: "done".into(),
                }],
                stop: StopReason::EndTurn,
            },
        ]);
        let opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        run_agent(opts).await.expect("run completes");

        let tags = event_tags(&transcript_path);
        let thinking_idx = tags.iter().position(|t| t == "thinking").unwrap();
        let call_idx = tags.iter().position(|t| t == "tool_call").unwrap();
        assert!(
            thinking_idx < call_idx,
            "on-disk order must match block order: {tags:?}"
        );
    }

    #[tokio::test]
    async fn prologue_records_seed_user_message_and_v2_run_start() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");
        let provider = MockProvider::new(vec![ScriptedTurn::AssistantBlocks {
            content: vec![ContentBlock::Text { text: "ok".into() }],
            stop: StopReason::EndTurn,
        }]);
        let mut opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        opts.prompt.initial_messages = vec![Message::user("earlier"), Message::assistant("noted")];
        run_agent(opts).await.expect("run completes");

        let events: Vec<rupu_transcript::Event> =
            rupu_transcript::JsonlReader::iter(&transcript_path)
                .unwrap()
                .filter_map(Result::ok)
                .collect();
        match &events[0] {
            rupu_transcript::Event::RunStart {
                schema,
                system_prompt,
                ..
            } => {
                assert_eq!(*schema, Some(2));
                assert!(system_prompt.is_some());
            }
            other => panic!("first event must be run_start, got {other:?}"),
        }
        // Every run announces its resolved model limits right after RunStart,
        // then the tools its model was offered and why (W2).
        assert!(matches!(
            &events[1],
            rupu_transcript::Event::Notice { kind, .. } if kind == "model_limits"
        ));
        assert!(matches!(
            &events[2],
            rupu_transcript::Event::ToolGrant { .. }
        ));
        assert!(matches!(
            &events[3],
            rupu_transcript::Event::Seed {
                message_count: 2,
                ..
            }
        ));
        assert!(matches!(
            &events[4],
            rupu_transcript::Event::UserMessage { .. }
        ));
    }

    #[tokio::test]
    async fn unknown_tool_transcript_error_matches_what_the_model_is_fed() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");
        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantToolUse {
                text: None,
                tool_id: "c1".into(),
                tool_name: "no_such_tool".into(),
                tool_input: serde_json::json!({}),
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantBlocks {
                content: vec![ContentBlock::Text {
                    text: "done".into(),
                }],
                stop: StopReason::EndTurn,
            },
        ]);
        let opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        let result = run_agent(opts).await.expect("run completes");
        // The recorded error string and the fed tool_result content must agree.
        let recorded_error = rupu_transcript::JsonlReader::iter(&transcript_path)
            .unwrap()
            .filter_map(Result::ok)
            .find_map(|e| match e {
                rupu_transcript::Event::ToolResult {
                    error: Some(err), ..
                } => Some(err),
                _ => None,
            })
            .expect("tool_result with error");
        let fed = result
            .final_messages
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .expect("fed tool_result block");
        assert_eq!(fed, format!("error: {recorded_error}\n"));
    }

    #[tokio::test]
    async fn assistant_message_thinking_is_none_without_reasoning() {
        // Backward compatibility: a response with no reasoning behaves exactly
        // as it does today.
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");

        let provider = MockProvider::new(vec![ScriptedTurn::AssistantText {
            text: "plain answer".into(),
            stop: StopReason::EndTurn,
            input_tokens: 1,
            output_tokens: 1,
        }]);
        let opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        run_agent(opts).await.expect("run completes");

        let msgs = assistant_messages(&transcript_path);
        assert_eq!(
            msgs.len(),
            1,
            "expected one assistant message, got {msgs:?}"
        );
        assert_eq!(msgs[0].0, "plain answer");
        assert_eq!(msgs[0].1, None, "no reasoning → no thinking field");
    }

    #[tokio::test]
    async fn thinking_emits_once_before_multiple_text_blocks() {
        // New contract: reasoning is its own `Thinking` event, emitted once
        // in provider order, never duplicated onto (or split across) the
        // `AssistantMessage` events for the text blocks that follow it.
        let tmp = tempfile::tempdir().expect("tmpdir");
        let transcript_path = tmp.path().join("run.jsonl");

        let provider = MockProvider::new(vec![ScriptedTurn::AssistantBlocks {
            content: vec![
                reasoning("thought"),
                ContentBlock::Text { text: "a".into() },
                ContentBlock::Text { text: "b".into() },
            ],
            stop: StopReason::EndTurn,
        }]);
        let opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        run_agent(opts).await.expect("run completes");

        let events: Vec<Event> = rupu_transcript::JsonlReader::iter(&transcript_path)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        let thinking_count = events
            .iter()
            .filter(|e| matches!(e, Event::Thinking { .. }))
            .count();
        assert_eq!(thinking_count, 1, "reasoning must emit exactly once");

        let msgs = assistant_messages(&transcript_path);
        assert_eq!(
            msgs.len(),
            2,
            "expected two assistant messages, got {msgs:?}"
        );
        assert_eq!(msgs[0].0, "a");
        assert_eq!(
            msgs[0].1, None,
            "the v2 writer never populates the legacy field"
        );
        assert_eq!(msgs[1].0, "b");
        assert_eq!(
            msgs[1].1, None,
            "the v2 writer never populates the legacy field"
        );

        let tags: Vec<&str> = events
            .iter()
            .map(|e| match e {
                Event::Thinking { .. } => "thinking",
                Event::AssistantMessage { .. } => "assistant_message",
                _ => "other",
            })
            .collect();
        let thinking_idx = tags.iter().position(|t| *t == "thinking").unwrap();
        let first_msg_idx = tags.iter().position(|t| *t == "assistant_message").unwrap();
        assert!(
            thinking_idx < first_msg_idx,
            "thinking must precede the text blocks it motivated: {tags:?}"
        );
    }
}

/// Shared test-only helpers reachable from sibling modules (`replay.rs`'s
/// round-trip tests) as `crate::runner::tests::opts_for`. `opts_for` itself
/// is defined in `reasoning_tests` (it has no reasoning-specific behavior —
/// it just happened to be written there first); this module re-exports it
/// under the name external test modules expect rather than duplicating the
/// ~20-line `AgentRunOpts` literal.
#[cfg(test)]
pub(crate) mod tests {
    pub(crate) use super::reasoning_tests::opts_for;
}

#[cfg(test)]
mod skill_load_tests {
    use super::*;

    fn load(name: &str, hash: &str) -> serde_json::Value {
        serde_json::json!({
            "skill": name,
            "layer": "global",
            "content_hash": hash,
            "base_dir": format!("/h/skills/{name}"),
            "changed": false,
            "allowed_tools": [],
        })
    }

    #[test]
    fn the_loaded_set_keeps_one_entry_per_skill_most_recent_last() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = JsonlWriter::create(dir.path().join("t.jsonl")).unwrap();
        let grant = ResolvedGrant::default();
        let mut loaded = Vec::new();
        for (name, hash) in [("a", "h1"), ("b", "h2"), ("a", "h3")] {
            record_skill_load(&mut writer, &grant, &mut loaded, &load(name, hash)).unwrap();
        }
        let entry = |name: &str, hash: &str| LoadedSkill {
            name: name.into(),
            content_hash: hash.into(),
        };
        assert_eq!(loaded, vec![entry("b", "h2"), entry("a", "h3")]);
    }
}

#[cfg(test)]
#[path = "approval_tests.rs"]
mod approval_tests;

#[cfg(test)]
mod session_stop_tests;

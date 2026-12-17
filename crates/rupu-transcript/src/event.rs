//! Event schema for rupu transcripts. See the Slice A spec for details.
//!
//! All events are tagged JSON objects with a `type` discriminator and a
//! `data` payload. JSONL on disk is one event per line.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// Tag strings (post `rename_all = "snake_case"`) for every variant except
/// [`Event::Unknown`]. Used by the hand-written [`Deserialize`] impl below
/// to recognize a known `type` before handing off to the derive-generated
/// logic — see that impl's doc comment for why this indirection exists.
/// Kept in sync by construction: every variant has a roundtrip test
/// (`event::tests` / `tests/it/roundtrip.rs`) that would start failing (parsing
/// as `Unknown` instead of the real variant) if its tag were missing here.
const KNOWN_EVENT_TAGS: &[&str] = &[
    "run_start",
    "turn_start",
    "assistant_delta",
    "assistant_message",
    "tool_call",
    "tool_result",
    "tool_approval",
    "file_edit",
    "command_run",
    "action_emitted",
    "gate_requested",
    "turn_end",
    "usage",
    "run_complete",
    "tool_audit",
    "net_flow",
    "thinking",
    "thinking_delta",
    "user_message",
    "seed",
    "compaction",
    "notice",
    "outcome",
    "recovery",
    "assistant_block",
    "tool_grant",
    "skill_index",
    "skill_load",
    "message",
    "injected",
];

/// Broker-authored, exact-call approval evidence. The current operator
/// decision must still be read from the owning broker before UI mutation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolApprovalRecord {
    pub schema_version: u32,
    pub cp_instance_id: String,
    pub broker_epoch: String,
    pub approval_id: String,
    pub session_id: String,
    pub root_turn_run_id: String,
    pub run_id: String,
    pub parent_run_id: Option<String>,
    pub workspace_id: String,
    pub turn_index: u64,
    pub tool_call_id: String,
    pub call_sequence: u64,
    pub tool: String,
    pub effect: String,
    pub state: String,
    pub intent_fingerprint: String,
    pub review_fingerprint: String,
    pub expires_at_ms: u64,
}

/// One tool in a [`Event::ToolGrant`]: its canonical name and why it was
/// offered (`declared`, `declared:scm.*`, `default`, `ambient:concerns`,
/// `origin:injected`, …).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolGrantEntry {
    pub tool: String,
    pub reasons: Vec<String>,
    /// Exact remote identity, absent for builtins and older transcripts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteToolIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteToolIdentity {
    pub server: String,
    pub tool: String,
}

/// A tool a [`Event::ToolGrant`] could not offer, and the services it
/// needs that the run lacks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolGrantMissing {
    pub tool: String,
    pub missing: Vec<String>,
}

/// One skill in a [`Event::SkillIndex`]: the name it binds, its layer
/// (`global` / `project`), its stamp at run start (a later load compares
/// against it), whether its body is preloaded, whether the model's index
/// lists it (`false` when preloaded or `disable-model-invocation`), and why
/// the run has it (`agent`, `launch`, `session`, `operator`; transcripts
/// written before the rename say `step` for `launch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillIndexEntry {
    pub name: String,
    pub layer: String,
    pub stamp: String,
    pub preload: bool,
    pub indexed: bool,
    pub reason: String,
    /// The skill came from a bundle shipped with the run (a placed unit),
    /// not from the host's own skills directories.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shipped: bool,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    remote = "Self",
    tag = "type",
    content = "data",
    rename_all = "snake_case"
)]
pub enum Event {
    RunStart {
        run_id: String,
        workspace_id: String,
        agent: String,
        provider: String,
        model: String,
        started_at: DateTime<Utc>,
        mode: RunMode,
        /// Transcript schema version. `None` = v1 (pre-2026-08-31 writer).
        #[serde(skip_serializing_if = "Option::is_none", default)]
        schema: Option<u32>,
        /// The effective system prompt actually sent (post coverage-section
        /// append). `None` on legacy transcripts.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        system_prompt: Option<String>,
        /// Human codename of this agent instance (`crew/role#n>…`).
        /// `None` on transcripts written before codenames existed.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        codename: Option<String>,
        /// Customer this run ran under (`rupu customer`), tri-state (see
        /// [`crate::recorded`]): `None` = the key is absent (a transcript
        /// written before customers existed), `Some(None)` = recorded "no
        /// customer" (written as `null`), `Some(Some(slug))` = the slug.
        #[serde(
            default,
            deserialize_with = "crate::recorded::deserialize",
            skip_serializing_if = "Option::is_none"
        )]
        customer: crate::recorded::RecordedField,
        /// The skill entries the run's launch granted on top of its agent's
        /// (a workflow step's `skills:`, `rupu run --skill`), as written:
        /// `*` stays `*`. `rupu run --continue` of a run without
        /// `launch_args` passes them again. Empty on transcripts written
        /// before the field existed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        launch_skills: Vec<String>,
        /// The launch's `preload_skills:` / `--preload-skill` entries,
        /// likewise.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        launch_preload_skills: Vec<String>,
        /// The run's own `rupu run` arguments (the tokens after `run`), with
        /// its effective values: the merged command for a continued run, no
        /// prompt and no `--continue`. `rupu run --continue` restores them.
        /// Empty for any other run, and on transcripts written before the
        /// field existed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        launch_args: Vec<String>,
    },
    TurnStart {
        turn_idx: u32,
    },
    AssistantDelta {
        content: String,
    },
    AssistantMessage {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        thinking: Option<String>,
    },
    ToolCall {
        call_id: String,
        tool: String,
        input: Value,
    },
    ToolApproval {
        record: ToolApprovalRecord,
    },
    ToolResult {
        call_id: String,
        output: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        error: Option<String>,
        duration_ms: u64,
        /// Optional structured payload emitted alongside the human/LLM-facing
        /// `output` string (e.g. ast_grep match + metavariable data). Additive
        /// and backward compatible — absent on legacy transcripts.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        structured: Option<Value>,
    },
    FileEdit {
        path: String,
        kind: FileEditKind,
        diff: String,
    },
    CommandRun {
        argv: Vec<String>,
        cwd: String,
        exit_code: i32,
        stdout_bytes: u64,
        stderr_bytes: u64,
    },
    ActionEmitted {
        kind: String,
        payload: Value,
        allowed: bool,
        applied: bool,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        reason: Option<String>,
    },
    GateRequested {
        gate_id: String,
        prompt: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        decision: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        decided_by: Option<String>,
    },
    TurnEnd {
        turn_idx: u32,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        tokens_in: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        tokens_out: Option<u64>,
        /// The provider's wire stop value for the turn (e.g. `end_turn`,
        /// `max_output_tokens`), when known.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        stop_reason: Option<String>,
        /// Provider response id for the turn, when non-empty.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        response_id: Option<String>,
        /// The typed stop (spec §7.1). `None` on transcripts before 2026-10.
        #[serde(skip_serializing_if = "Option::is_none", default)]
        stop: Option<crate::outcome::StopRecord>,
        /// The turn's content was discarded (a refused / blocked / retried
        /// turn): replay drops it, `final_turn_text` ignores it.
        #[serde(skip_serializing_if = "std::ops::Not::not", default)]
        discarded: bool,
    },
    Usage {
        provider: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        served_model: Option<String>,
        input_tokens: u32,
        output_tokens: u32,
        /// Prompt tokens served from the provider's prompt cache (cache
        /// reads) — a subset of `input_tokens`.
        #[serde(default)]
        cached_tokens: u32,
        /// Prompt tokens written to the provider's prompt cache on this call
        /// — a subset of `input_tokens`, like `cached_tokens`. Anthropic and
        /// OpenAI's Responses API report it; omitted when `0`, so older lines
        /// and non-caching providers' lines are unchanged.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        cache_write_tokens: u32,
        /// The share of `cache_write_tokens` written at the provider's LONG
        /// cache lifetime (Anthropic 1 h, OpenAI 12 h), billed at a higher
        /// write rate. Omitted when `0`.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        cache_write_long_tokens: u32,
        /// The provider gave no cache-write count for this call (as opposed
        /// to reporting `0`): any writes are inside `input_tokens`, priced as
        /// plain input, so a cost on a model that bills writes is partial.
        /// Omitted when `false`, which is also how older lines read.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cache_write_unreported: bool,
        /// Why this call happened, when it is not a normal agent turn.
        /// `Some("compaction")` = the context-compaction summariser call —
        /// real, billed spend that is NOT an agent turn (turn counters skip
        /// it; token/cost totals include it). `None` = a normal turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        purpose: Option<String>,
    },
    RunComplete {
        run_id: String,
        status: RunStatus,
        total_tokens: u64,
        duration_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        outcome: Option<crate::outcome::OutcomeRecord>,
    },
    /// The audit line for one tool call: every call ends in exactly one
    /// (W2), allowed or not, whatever the tool. Emitted from two choke
    /// points: the agent loop for every call a model makes (builtins,
    /// coverage/findings, connector and injected tools, including calls the
    /// permission policy denies and names the run doesn't offer), and
    /// `execute_action_step` for `action:`-node calls. NEVER confuse this
    /// with `ActionEmitted` (the older, `action:`-step-only envelope) —
    /// `ToolAudit` is emitted *alongside* `ActionEmitted` for action steps,
    /// not instead of it.
    ToolAudit {
        /// The tool name as the model called it (canonical or a legacy
        /// alias), matching the call's `tool_call` line; for an `action:`
        /// node, the step's tool.
        tool: String,
        /// Whether `tool` appears in the step's `actions:` allowlist.
        /// `false` both when `actions:` is empty/absent (the step is
        /// unrestricted — NOT a violation) and when `actions:` is
        /// non-empty but doesn't name this tool. Use `restricted` to
        /// tell those two apart.
        declared: bool,
        /// Whether `tool` is covered by the run's grant (wildcard-expanded,
        /// evaluated BEFORE any `actions:` narrowing — see
        /// `rupu_tools::ResolvedGrant::granted_before_narrowing`). For an
        /// `action:` node (no agent grant concept applies) this is always
        /// `true`.
        granted: bool,
        /// Whether the call was actually denied — not in the run's grant
        /// (`decision: not_granted`) or refused by the permission policy or
        /// the tool's own gate (`denied:*`).
        blocked: bool,
        /// Whether the step declared a non-empty `actions:` allowlist
        /// at all (disambiguates `declared: false`; see its doc).
        restricted: bool,
        /// Why the tool was in the run's grant (`tool_grant`), as
        /// comma-separated reasons: `declared`, `declared:<wildcard>`,
        /// `default`, `ambient:<source>`, `origin:<source>` — or `action`
        /// for an `action:` step's own tool. Absent for a call the grant
        /// didn't cover and on lines written before grants.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// What happened to the call: `allowed`, `denied:<reason>`
        /// (`denied:readonly`, `denied:operator`, `denied:tool` when the
        /// tool's own gate refused — the MCP dispatcher's — and
        /// `denied:operator_stop`) or `not_granted` (the
        /// model named a tool the run doesn't offer). Absent on lines
        /// written before every call was audited.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<String>,
    },
    /// The tools a run offered its model, and why — written once, right
    /// after `run_start` (W2). `entries` is exactly the model's tool list.
    ToolGrant {
        entries: Vec<ToolGrantEntry>,
        /// Connector tools the step's `actions:` removed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        narrowed: Vec<String>,
        /// Tools named exactly in `tools:` that the run can't serve; each
        /// also gets a `tool_unavailable` notice.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unavailable: Vec<ToolGrantMissing>,
        /// Tools a wildcard (or the default grant) matched that the run
        /// can't serve. Not offered, no notice.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<ToolGrantMissing>,
    },
    /// The skills a run bound, written once after `tool_grant` when the
    /// run has any.
    SkillIndex {
        skills: Vec<SkillIndexEntry>,
    },
    /// A skill's content entered the conversation. `via` is `model`
    /// (`skills.load`), `preload`, `operator`, `reattach` (after a
    /// compaction) or `continuation` (carried from a continued run).
    SkillLoad {
        name: String,
        layer: String,
        content_hash: String,
        base_dir: String,
        via: String,
    },
    /// One outbound network flow attributed to this run.
    ///
    /// Phase 1 covers rupu's OWN egress — provider APIs, SCM connectors,
    /// MCP, webhooks. It does NOT cover the agent's `bash` subprocess
    /// traffic; `flow.fidelity` states what is actually known. See
    /// docs/superpowers/specs/2026-08-03-rupu-netflow-observability-design.md
    ///
    /// Boxed: `FlowRecord` dwarfs every other variant and clippy's
    /// `large_enum_variant` denies otherwise.
    NetFlow {
        flow: Box<rupu_netflow::FlowRecord>,
    },
    /// One model reasoning block, in its true position within the turn's
    /// block order. `raw` is the producing provider's byte-exact block
    /// (signature payloads included) — persisted for replay, never for
    /// display. `text: None` means redacted / display-omitted reasoning:
    /// the block existed, its content is not human-readable.
    Thinking {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        text: Option<String>,
        provider: String,
        model: String,
        raw: Value,
    },
    /// A streamed chunk of reasoning text — the thinking counterpart of
    /// `AssistantDelta`. After-the-fact renderers drop it (the committed
    /// `Thinking` event carries the whole block); live tails may stream it.
    ThinkingDelta {
        content: String,
    },
    /// The user turn appended for this run (`opts.user_message`). Absent on
    /// seed-only resumes.
    UserMessage {
        content: String,
    },
    /// The pre-existing conversation this run was seeded with
    /// (`opts.initial_messages`, e.g. a session's history or an orchestrator
    /// pause/resume seed). Stored ONCE, not re-embedded per turn (spec §3
    /// seed dedup rule): `source_transcript` names a transcript whose
    /// replay-reconstruction equals the seed byte-exact (chains resolve
    /// recursively); `messages` is the full inline `Vec<Message>` fallback
    /// (reasoning `raw` intact) when no caller vouches for a source.
    /// Exactly one of the two is `Some`. `sha256` is over the canonical
    /// seed JSON either way, so replay verifies the chain instead of
    /// trusting it.
    Seed {
        message_count: u32,
        sha256: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        source_transcript: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        messages: Option<Value>,
    },
    /// Context compaction rewrote the conversation. `messages` is the full
    /// post-compaction `Vec<Message>` — the only way a reader can know the
    /// conversation state the following turns were actually built from.
    Compaction {
        seq: u32,
        summarized_messages: u32,
        backup_path: String,
        messages: Value,
    },
    /// A runtime intervention worth showing but not part of the
    /// conversation: `kind` ∈ {"context_trim", "provider_retry",
    /// "model_limits", "model_limits_clamped", "permission_mode_degraded",
    /// "tool_unavailable", "skill_not_indexed", "skill_changed",
    /// "skill_missing", "skill_tools_missing", "skill_reattach_truncated"}
    /// today.
    Notice {
        kind: String,
        message: String,
    },
    /// A classified non-normal reply or provider error (spec §7.1).
    Outcome {
        turn_idx: u32,
        outcome: crate::outcome::OutcomeRecord,
    },
    /// One recovery action taken for an outcome (spec §5.2). Rendered in
    /// order after its `Outcome`, the pair reads as a timeline.
    Recovery {
        outcome_id: String,
        /// 0 = in place, 1 = same provider, 2 = other provider, 3 = operator.
        rung: u8,
        action: crate::outcome::RecoveryAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Replay appends the NEXT turn's assistant content to the previous
        /// assistant message (a `pause_turn` continuation).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        merge_into_previous: bool,
        /// The next turn's text continues this turn's answer (a truncation
        /// continuation): `final_turn_text` joins across the boundary.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        continues_output: bool,
    },
    /// A reply content block with no event of its own, in its position
    /// among the turn's `AssistantMessage` / `Thinking` / `ToolCall` events
    /// (spec 2026-10-01 §4.5, §7.1): an Anthropic server-side `fallback`
    /// boundary, or a block rupu does not model (`unknown`, with the
    /// provider's raw payload). `block` is the provider-neutral
    /// `ContentBlock` JSON (`{"type":"fallback","from_model":…,"to_model":…}`
    /// / `{"type":"unknown","provider":…,"raw":…}`); replay folds it back
    /// into the assistant message at this position, so the conversation it
    /// rebuilds matches what the runner sent.
    ///
    /// `abandoned`: a block the API discarded at a mid-output server-side
    /// fallback (a `tool_use` or reasoning block before the turn's last
    /// `fallback`). It was never dispatched or kept in the conversation;
    /// it is written so the reply is shown whole, and replay skips it.
    AssistantBlock {
        block: Value,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        abandoned: bool,
    },
    /// A message the run sent or received in its message space (spec F1a
    /// §6). `sent` is written right after the messaging tool's
    /// `tool_result`; `received` right before the model call that sees it
    /// (`via: injected`), one event per message. `id` is the message's id in
    /// the space's `log.jsonl`.
    Message {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        direction: crate::messages::MessageDirection,
        from: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_codename: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
        /// `post`, `direct`, `broadcast`, `directive`, `retract`,
        /// `operator`.
        kind: String,
        /// Recorded board subtype; absent in legacy messages and non-posts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        post_kind: Option<String>,
        body: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        urgent: bool,
        via: crate::messages::MessageVia,
        /// Where a sent message went (`resolved`, `undelivered`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<Value>,
    },
    /// Context a collector put in front of the model (spec F1a §6). Every
    /// `once` injection is written, at its position in the conversation, so
    /// replay re-inserts it; an `every_turn` one only when its content
    /// changed since the turn before. `content` is the collector's raw text,
    /// before its injected-data framing.
    Injected {
        source: String,
        kind: String,
        /// `once` or `every_turn`.
        cadence: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        message_ids: Vec<String>,
    },
    /// Forward-compatibility catch-all: a line whose `type` this binary
    /// doesn't know. Keeps the payload so readers can render it and the CP
    /// can pass it through verbatim. Never written by rupu itself.
    #[serde(skip)]
    Unknown {
        tag: String,
        data: Value,
    },
}

// `#[serde(remote = "Self")]` above turns the derive output into inherent
// `Event::serialize`/`Event::deserialize` associated functions instead of
// trait impls (the standard trick for hooking custom logic around derived
// serde code — see https://serde.rs/remote-derive.html). We need that hook
// because `Unknown` is `#[serde(skip)]`: it carries the raw tag and data of
// a line this binary does not know, so the derive can neither produce nor
// consume it. (`#[serde(other)]` cannot do this job: for an *adjacently*
// tagged enum it still tries to deserialize the unrecognized tag's
// `content` as the catch-all variant, which fails for any real payload.)
// So we peek the `type` tag ourselves first via a generic
// `serde_json::Value` buffer, and only hand off to the derived
// `Event::deserialize` when the tag is one we recognize; an unrecognized
// tag short-circuits straight to `Event::Unknown { tag, data }` without
// ever trying to interpret `content`. Serialization mirrors it: `Unknown`
// is written back as its original `type` + `data`.
//
// This fallback must stay NARROW: `Event::Unknown` is reserved for a
// well-formed line whose `type` is a string that just isn't one we know
// about (forward compatibility with a future writer). Anything structurally
// malformed — no top-level JSON object at all, an object with no `type`
// key, or a `type` that isn't a string — is genuine corruption and must
// still fail with a real deserialize error (the `reader.rs` module doc's
// "bad JSON lines mid-file are returned as `Err(ReadError::Parse)`"
// contract depends on this), so those shapes are explicitly rejected up
// front / delegated to the derived parser's own error paths rather than
// being swallowed into `Unknown`.
impl Serialize for Event {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Event::Unknown { tag, data } => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(None)?;
                map.serialize_entry("type", tag)?;
                if !data.is_null() {
                    map.serialize_entry("data", data)?;
                }
                map.end()
            }
            other => Event::serialize(other, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        // Anything other than a JSON object can't carry a `type` tag at
        // all — that's corruption, not an unrecognized-but-valid event.
        let Some(obj) = value.as_object() else {
            return Err(serde::de::Error::custom(format!(
                "invalid type: expected a JSON object with a \"type\" field, got {value}"
            )));
        };
        match obj.get("type") {
            // Well-formed (object, string tag) but not one we know:
            // forward-compatible `Unknown`, never an error.
            Some(Value::String(tag)) if !KNOWN_EVENT_TAGS.contains(&tag.as_str()) => {
                Ok(Event::Unknown {
                    tag: tag.clone(),
                    data: obj.get("data").cloned().unwrap_or(Value::Null),
                })
            }
            // Known tag, missing tag, or a non-string tag all fall through
            // to the derived parser: it accepts the known-tag shape, and
            // produces a real error (missing field / wrong type) for the
            // other two — neither should silently become `Unknown`.
            _ => Event::deserialize(value).map_err(serde::de::Error::custom),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Ok,
    Error,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    Ask,
    Bypass,
    Readonly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileEditKind {
    Create,
    Modify,
    Delete,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_call_approval_event_roundtrips_without_review_arguments() {
        let record: ToolApprovalRecord = serde_json::from_value(serde_json::json!({
            "schema_version":1,"cp_instance_id":"instance_fixture","broker_epoch":"epoch_fixture",
            "approval_id":"approval_fixture","session_id":"ses_fixture","root_turn_run_id":"run_fixture",
            "run_id":"run_child_fixture","parent_run_id":"run_fixture","workspace_id":"ws_fixture",
            "turn_index":3,"tool_call_id":"call_fixture","call_sequence":2,"tool":"core.write_file",
            "effect":"write","state":"pending","intent_fingerprint":"intent_fixture",
            "review_fingerprint":"review_fixture","expires_at_ms":1000
        })).unwrap();
        let event = Event::ToolApproval { record };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "tool_approval");
        assert_eq!(value["data"]["record"]["run_id"], "run_child_fixture");
        assert!(value["data"]["record"].get("review").is_none());
        assert!(value["data"]["record"].get("input").is_none());
        assert_eq!(serde_json::from_value::<Event>(value).unwrap(), event);
    }

    #[test]
    fn tool_audit_roundtrips_with_the_adjacently_tagged_shape() {
        // The CP web reads this as `{"type":"tool_audit","data":{...}}` —
        // the SAME tag="type"/content="data" envelope every other Event
        // variant gets (see `rupu-cp/web/src/lib/transcript.ts`'s doc
        // comment). Assert the wire shape explicitly so this never
        // regresses to a flat `{"type":...,"tool":...}` shape.
        let e = Event::ToolAudit {
            tool: "issues.create".into(),
            declared: false,
            granted: true,
            blocked: false,
            restricted: false,
            reason: None,
            decision: None,
        };
        let s = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "tool_audit");
        assert_eq!(v["data"]["tool"], "issues.create");
        assert_eq!(v["data"]["granted"], true);
        assert_eq!(v["data"]["blocked"], false);
        // Old readers' shape: the optional fields are omitted when absent.
        assert!(v["data"].get("reason").is_none());
        assert!(v["data"].get("decision").is_none());

        let back: Event = serde_json::from_str(&s).unwrap();
        assert_eq!(back, e);

        // The W2 fields roundtrip, and a pre-W2 line still parses.
        let e = Event::ToolAudit {
            tool: "write_file".into(),
            declared: false,
            granted: true,
            blocked: true,
            restricted: false,
            reason: Some("declared".into()),
            decision: Some("denied:readonly".into()),
        };
        let back: Event = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back, e);
        let old = r#"{"type":"tool_audit","data":{"tool":"t","declared":false,"granted":true,"blocked":false,"restricted":false}}"#;
        assert!(matches!(
            serde_json::from_str::<Event>(old).unwrap(),
            Event::ToolAudit {
                reason: None,
                decision: None,
                ..
            }
        ));
    }

    #[test]
    fn tool_result_structured_roundtrips_and_is_omitted_when_none() {
        // Present:
        let e = Event::ToolResult {
            call_id: "c1".into(),
            output: "ok".into(),
            error: None,
            duration_ms: 5,
            structured: Some(serde_json::json!({"tool":"ast_grep","matchCount":2})),
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains("\"structured\""));
        let back: Event = serde_json::from_str(&s).unwrap();
        match back {
            Event::ToolResult {
                structured: Some(v),
                ..
            } => {
                assert_eq!(v["matchCount"], 2);
            }
            _ => panic!("expected ToolResult with structured=Some"),
        }

        // Absent -> omitted from JSON, and old JSON without the field still parses.
        let e2 = Event::ToolResult {
            call_id: "c2".into(),
            output: "ok".into(),
            error: None,
            duration_ms: 1,
            structured: None,
        };
        let s2 = serde_json::to_string(&e2).unwrap();
        assert!(!s2.contains("structured"));
        let legacy =
            r#"{"type":"tool_result","data":{"call_id":"c3","output":"x","duration_ms":0}}"#;
        let parsed: Event = serde_json::from_str(legacy).unwrap();
        assert!(matches!(
            parsed,
            Event::ToolResult {
                structured: None,
                ..
            }
        ));
    }

    #[test]
    fn netflow_event_round_trips() {
        use rupu_netflow::{Fidelity, FlowCtx, FlowId, FlowRecord, Origin, Outcome};

        let flow = FlowRecord {
            id: FlowId::from_parts(5, 5),
            ts: chrono::Utc::now(),
            ctx: FlowCtx {
                run_id: Some("run-9".into()),
                step_id: Some("step-1".into()),
                agent: Some("reviewer".into()),
                workspace_id: Some("ws".into()),
                tool_call_id: None,
                origin: Origin::Provider("anthropic".into()),
            },
            fidelity: Fidelity::Http,
            method: "POST".into(),
            scheme: "https".into(),
            host: "api.anthropic.com".into(),
            port: 443,
            path: "/v1/messages".into(),
            peer_ip: None,
            resolved_ips: vec![],
            http_version: Some("HTTP/1.1".into()),
            status: Some(200),
            outcome: Outcome::Ok,
            error: None,
            bytes_out: Some(10),
            bytes_in: Some(20),
            body_complete: true,
            process: None,
            local_addr: None,
            direction: None,
            ttfb_ms: Some(5),
            duration_ms: Some(50),
        };

        let event = Event::NetFlow {
            flow: Box::new(flow),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""type":"net_flow""#));

        let back: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(event, back);
    }

    #[test]
    fn legacy_transcripts_without_netflow_still_parse() {
        // A transcript written before this variant existed must still read.
        let line = r#"{"type":"turn_start","data":{"turn_idx":0}}"#;
        let back: Event = serde_json::from_str(line).unwrap();
        assert!(matches!(back, Event::TurnStart { turn_idx: 0 }));
    }

    #[test]
    fn thinking_event_roundtrips_with_raw_payload() {
        let e = Event::Thinking {
            text: Some("weighing options".into()),
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            raw: serde_json::json!({"type":"thinking","thinking":"weighing options","signature":"sig-x"}),
        };
        let s = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "thinking");
        assert_eq!(v["data"]["raw"]["signature"], "sig-x");
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);

        // Redacted: text omitted from JSON entirely, parses back as None.
        let redacted = Event::Thinking {
            text: None,
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            raw: serde_json::json!({"type":"redacted_thinking","data":"opaque"}),
        };
        let s2 = serde_json::to_string(&redacted).unwrap();
        assert!(!s2.contains("\"text\""));
        assert_eq!(serde_json::from_str::<Event>(&s2).unwrap(), redacted);
    }

    #[test]
    fn new_v2_variants_roundtrip() {
        for (e, tag) in [
            (
                Event::ThinkingDelta {
                    content: "chunk".into(),
                },
                "thinking_delta",
            ),
            (
                Event::UserMessage {
                    content: "do the task".into(),
                },
                "user_message",
            ),
            (
                Event::Seed {
                    message_count: 3,
                    sha256: "ab".repeat(32),
                    source_transcript: None,
                    messages: Some(serde_json::json!([{"role":"user","content":[]}])),
                },
                "seed",
            ),
            (
                Event::Seed {
                    message_count: 7,
                    sha256: "cd".repeat(32),
                    source_transcript: Some("/w/.rupu/transcripts/run_prev.jsonl".into()),
                    messages: None,
                },
                "seed",
            ),
            (
                Event::Compaction {
                    seq: 1,
                    summarized_messages: 12,
                    backup_path: "/tmp/b.json".into(),
                    messages: serde_json::json!([]),
                },
                "compaction",
            ),
            (
                Event::Notice {
                    kind: "context_trim".into(),
                    message: "trimmed".into(),
                },
                "notice",
            ),
            (
                Event::ToolGrant {
                    entries: vec![ToolGrantEntry {
                        remote: None,
                        tool: "findings.report".into(),
                        reasons: vec!["declared".into(), "ambient:concerns".into()],
                    }],
                    narrowed: vec!["scm.prs.get".into()],
                    unavailable: vec![ToolGrantMissing {
                        tool: "board.post".into(),
                        missing: vec!["message_bus".into()],
                    }],
                    skipped: vec![],
                },
                "tool_grant",
            ),
            (
                Event::SkillIndex {
                    skills: vec![SkillIndexEntry {
                        name: "pdf".into(),
                        layer: "global".into(),
                        stamp: "ab".repeat(32),
                        preload: false,
                        indexed: true,
                        reason: "agent".into(),
                        shipped: false,
                    }],
                },
                "skill_index",
            ),
            (
                Event::SkillLoad {
                    name: "pdf".into(),
                    layer: "global".into(),
                    content_hash: "cd".repeat(32),
                    base_dir: "/h/skills/pdf".into(),
                    via: "model".into(),
                },
                "skill_load",
            ),
        ] {
            let s = serde_json::to_string(&e).unwrap();
            let v: serde_json::Value = serde_json::from_str(&s).unwrap();
            assert_eq!(v["type"], tag);
            assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);
        }
    }

    #[test]
    fn unrecognized_event_type_parses_as_unknown_not_error() {
        let line = r#"{"type":"hologram_projection","data":{"x":1}}"#;
        assert_eq!(
            serde_json::from_str::<Event>(line).unwrap(),
            Event::Unknown {
                tag: "hologram_projection".into(),
                data: serde_json::json!({"x":1}),
            }
        );
    }

    // The three malformed shapes below must all be real deserialize errors,
    // never `Event::Unknown` — `Unknown` is reserved for a well-formed
    // object whose string `type` just isn't one we recognize. Silently
    // downgrading corruption to `Unknown` would break the documented
    // `reader.rs` contract that bad JSON lines surface as
    // `Err(ReadError::Parse)`.

    #[test]
    fn object_missing_type_key_is_a_deserialize_error() {
        let line = r#"{"data":{"turn_idx":0}}"#;
        assert!(serde_json::from_str::<Event>(line).is_err());
    }

    #[test]
    fn non_string_type_is_a_deserialize_error() {
        let line = r#"{"type":123,"data":{}}"#;
        assert!(serde_json::from_str::<Event>(line).is_err());
    }

    #[test]
    fn non_object_top_level_is_a_deserialize_error() {
        assert!(serde_json::from_str::<Event>("[1,2,3]").is_err());
        assert!(serde_json::from_str::<Event>("42").is_err());
        assert!(serde_json::from_str::<Event>("\"just a string\"").is_err());
        assert!(serde_json::from_str::<Event>("null").is_err());
    }

    #[test]
    fn run_start_and_turn_end_additive_fields_are_optional_and_roundtrip() {
        // Legacy line without the new fields still parses.
        let legacy = r#"{"type":"turn_end","data":{"turn_idx":0,"tokens_in":1,"tokens_out":2}}"#;
        assert!(matches!(
            serde_json::from_str::<Event>(legacy).unwrap(),
            Event::TurnEnd {
                stop_reason: None,
                response_id: None,
                ..
            }
        ));
        let e = Event::TurnEnd {
            turn_idx: 4,
            tokens_in: Some(10),
            tokens_out: Some(20),
            stop_reason: Some("tool_use".into()),
            response_id: Some("msg_01".into()),
            stop: None,
            discarded: false,
        };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);

        let legacy_start = r#"{"type":"run_start","data":{"run_id":"r","workspace_id":"w","agent":"a","provider":"p","model":"m","started_at":"2026-08-31T00:00:00Z","mode":"bypass"}}"#;
        assert!(matches!(
            serde_json::from_str::<Event>(legacy_start).unwrap(),
            Event::RunStart {
                schema: None,
                system_prompt: None,
                ..
            }
        ));
    }

    #[test]
    fn run_start_customer_roundtrips_and_is_optional() {
        let e = Event::RunStart {
            run_id: "r".into(),
            workspace_id: "w".into(),
            agent: "a".into(),
            provider: "p".into(),
            model: "m".into(),
            started_at: "2026-08-31T00:00:00Z".parse().unwrap(),
            mode: RunMode::Bypass,
            schema: None,
            system_prompt: None,
            codename: None,
            customer: Some(Some("acme".into())),
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains(r#""customer":"acme""#), "{s}");
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);

        let legacy = r#"{"type":"run_start","data":{"run_id":"r","workspace_id":"w","agent":"a","provider":"p","model":"m","started_at":"2026-08-31T00:00:00Z","mode":"bypass"}}"#;
        assert!(matches!(
            serde_json::from_str::<Event>(legacy).unwrap(),
            Event::RunStart { customer: None, .. }
        ));
        let Event::RunStart {
            run_id,
            workspace_id,
            agent,
            provider,
            model,
            started_at,
            mode,
            ..
        } = e
        else {
            unreachable!()
        };
        let none = Event::RunStart {
            run_id,
            workspace_id,
            agent,
            provider,
            model,
            started_at,
            mode,
            schema: None,
            system_prompt: None,
            codename: None,
            customer: Some(None),
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        };
        // A recorded "no customer" is written as an explicit `null`, so a
        // reader can tell it from a transcript that predates customers.
        let s = serde_json::to_string(&none).unwrap();
        assert!(s.contains(r#""customer":null"#), "{s}");
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), none);
        let legacy_rt = serde_json::from_str::<Event>(legacy).unwrap();
        assert!(!serde_json::to_string(&legacy_rt)
            .unwrap()
            .contains("customer"));
    }
}

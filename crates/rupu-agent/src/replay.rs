//! Rebuild the exact provider conversation from a v2 transcript (spec §4).
//!
//! Inverse of the runner's emission contract: per turn, `Thinking` /
//! `AssistantMessage` / `ToolCall` / `AssistantBlock` events (in on-disk
//! order; an `abandoned` block is skipped) fold into one assistant `Message`; the turn's `ToolResult`s fold into the following
//! user message using the SAME error-formatting + clamp the runner feeds
//! the model; `Seed` initializes state; `Compaction` replaces it. A turn
//! with no `TurnEnd` (paused / aborted mid-turn) is dropped, matching the
//! runner, which never committed it to `messages` either. A turn whose
//! `TurnEnd` is `discarded` (a refused, retried or empty reply) is dropped
//! too, and a `Recovery { merge_into_previous }` makes the next kept turn's
//! assistant content join the previous assistant message (a `pause_turn`
//! continuation) — both as the runner does (response-outcomes spec §5.4).
//! A `once` `Injected` event re-inserts the collector context the runner
//! added at that point (spec F1a §6).
//!
//! Legacy (v1) transcripts reconstruct without reasoning blocks — the v1
//! `assistant_message.thinking` string has no `raw` payload to rebuild.

use rupu_providers::types::{ContentBlock, Message, Role};
use rupu_transcript::Event;
use std::collections::{HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ReplayError {
    #[error("malformed project-note context: {0}")]
    ProjectNotes(String),
    #[error("malformed seed messages: {0}")]
    Seed(serde_json::Error),
    #[error("malformed compaction messages: {0}")]
    Compaction(serde_json::Error),
    #[error("malformed assistant block: {0}")]
    AssistantBlock(serde_json::Error),
    #[error("seed references transcript {path}; use reconstruct_transcript to resolve chains")]
    SeedUnresolved { path: String },
    #[error("seed references transcript {path} but it could not be read: {source}")]
    SeedSource {
        path: String,
        source: rupu_transcript::ReadError,
    },
    #[error("seed hash mismatch for referenced transcript {path} (chain edited, pruned, or cross-version serialization drift)")]
    SeedHashMismatch { path: String },
    #[error("seed reference chain exceeds depth limit")]
    SeedChainTooDeep,
    #[error("seed reference chain revisits {path} — cyclic chain detected (self-reference or A→B→A loop)")]
    SeedChainCycle { path: String },
}

#[derive(Default)]
struct TurnAccum {
    assistant_blocks: Vec<ContentBlock>,
    call_order: Vec<String>,
    results: HashMap<String, (String, Option<String>)>,
}

impl TurnAccum {
    /// Drop a discarded turn's content (a refused, blocked, retried or empty
    /// reply): the runner never added it to the conversation.
    fn discard(&mut self) {
        self.assistant_blocks.clear();
        self.call_order.clear();
        self.results.clear();
    }

    /// Fold the turn into `messages`. With `merge`, the assistant blocks join
    /// the last message when it is an assistant message — the continuation
    /// of a `pause_turn`, which the runner appends the same way.
    fn flush_into(&mut self, messages: &mut Vec<Message>, merge: bool) {
        if !self.assistant_blocks.is_empty() {
            let blocks = std::mem::take(&mut self.assistant_blocks);
            match messages.last_mut() {
                Some(last) if merge && last.role == Role::Assistant => last.content.extend(blocks),
                _ => messages.push(Message {
                    role: Role::Assistant,
                    content: blocks,
                }),
            }
        }
        let blocks: Vec<ContentBlock> = self
            .call_order
            .drain(..)
            .filter_map(|id| {
                self.results.remove(&id).map(|(output, error)| {
                    let is_error = error.is_some();
                    let content = match error {
                        Some(e) => {
                            crate::runner::clamp_tool_result_text(&format!("error: {e}\n{output}"))
                        }
                        None => output,
                    };
                    ContentBlock::ToolResult {
                        tool_use_id: id,
                        content,
                        is_error,
                    }
                })
            })
            .collect();
        if !blocks.is_empty() {
            messages.push(Message {
                role: Role::User,
                content: blocks,
            });
        }
        self.results.clear();
    }
}

/// The run's loaded skills (spec 2026-10-12 §6): the latest `skill_load`
/// per name, preloads excluded (their bodies live in the system prompt),
/// most recently loaded last. The runner keeps its loaded set by the same
/// rule, so a continued run starts with exactly the set its predecessor had.
pub fn loaded_skills(events: &[Event]) -> Vec<crate::LoadedSkill> {
    let mut out: Vec<crate::LoadedSkill> = Vec::new();
    for e in events {
        if let Event::SkillLoad {
            name,
            content_hash,
            via,
            ..
        } = e
        {
            if via == "preload" {
                continue;
            }
            out.retain(|l| &l.name != name);
            out.push(crate::LoadedSkill {
                name: name.clone(),
                content_hash: content_hash.clone(),
            });
        }
    }
    out
}

/// Pure reconstruction: inline seeds only. A referenced seed errors with
/// `SeedUnresolved` — callers with filesystem access use
/// [`reconstruct_transcript`], which resolves chains.
pub fn reconstruct_messages(events: &[Event]) -> Result<Vec<Message>, ReplayError> {
    reconstruct_with(events, &mut |path| {
        Err(ReplayError::SeedUnresolved {
            path: path.to_string(),
        })
    })
}

/// Whether `path` replays to exactly `messages` — the condition for naming
/// it as the seed source of a run seeded with `messages`
/// (`AgentRunOpts::seed_source`), checked the way replay verifies a seed:
/// by the seed hash.
pub fn replays_to(path: &std::path::Path, messages: &[Message]) -> bool {
    reconstruct_transcript(path).is_ok_and(|replayed| {
        crate::runner::seed_sha256(&replayed) == crate::runner::seed_sha256(messages)
    })
}

/// Read `path` and reconstruct its conversation, resolving any
/// `Seed.source_transcript` reference chain ITERATIVELY — a bounded loop,
/// never recursion — and verifying every resolved link against its recorded
/// `sha256`.
///
/// A naive "each hop re-enters this function" recursive implementation blows
/// the thread stack on a self-referencing or A→B→A cyclic chain long before
/// any depth counter would catch it (each frame is large enough that a debug
/// build SIGABRTs well under 1024 hops). So chain *walking* happens in a
/// `loop` (phase 1 below) with a `HashSet` of visited transcript paths: a
/// path seen twice is `SeedChainCycle`, never a stack overflow. The existing
/// depth cap (`MAX_SEED_CHAIN_DEPTH`) still applies as a belt-and-braces
/// bound on very long but non-cyclic chains. Phase 2 then folds each link's
/// events with [`reconstruct_with`] — itself non-recursive — from the origin
/// outward, so hash verification still runs at every resolved link exactly
/// as a single-hop resolve would.
pub fn reconstruct_transcript(path: &std::path::Path) -> Result<Vec<Message>, ReplayError> {
    // Phase 1: walk the reference chain from `path` back to a self-contained
    // origin (an inline seed, no seed at all, or a malformed seed with
    // neither field set — see `seed_reference`'s doc). `chain[0]` is `path`
    // itself; `chain`'s last entry is the origin that needs no further
    // resolution.
    let mut chain: Vec<(String, Vec<Event>)> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();

    let mut current = path.display().to_string();
    loop {
        if !visited.insert(current.clone()) {
            return Err(ReplayError::SeedChainCycle { path: current });
        }
        // `chain.len()` here is the number of hops already resolved before
        // `current` — the same count a recursive `depth` parameter would
        // have carried into this hop.
        if chain.len() as u32 > MAX_SEED_CHAIN_DEPTH {
            return Err(ReplayError::SeedChainTooDeep);
        }
        let events = read_transcript_events(std::path::Path::new(&current))?;
        let next = seed_reference(&events);
        chain.push((current.clone(), events));
        match next {
            Some(src) => current = src,
            None => break,
        }
    }

    // Phase 2: fold from the origin outward. Each link's own resolve
    // callback only ever needs the PRECEDING link's already-computed
    // messages (looked up by path), never re-entering the chain walk.
    let mut resolved: HashMap<String, Vec<Message>> = HashMap::new();
    for (p, events) in chain.into_iter().rev() {
        let already_resolved = &resolved;
        let messages = reconstruct_with(&events, &mut |src| {
            already_resolved.get(src).cloned().ok_or_else(|| {
                // Unreachable given the phase-1 walk above (every reference
                // this file's Seed event could carry was already resolved
                // before we get here) — guarded rather than panicking, in
                // case a future writer ever breaks the
                // one-seed-event-per-transcript assumption `seed_reference`
                // relies on.
                ReplayError::SeedUnresolved {
                    path: src.to_string(),
                }
            })
        })?;
        resolved.insert(p, messages);
    }
    Ok(resolved
        .remove(&path.display().to_string())
        .unwrap_or_default())
}

const MAX_SEED_CHAIN_DEPTH: u32 = 1024;

/// Read and parse `path`'s JSONL events, mapping an unreadable file to
/// `ReplayError::SeedSource`. Bad JSON lines mid-file are tolerated (masked
/// by `filter_map(Result::ok)`), matching `JsonlReader`'s documented
/// aborted-write tolerance.
fn read_transcript_events(path: &std::path::Path) -> Result<Vec<Event>, ReplayError> {
    let iter = rupu_transcript::JsonlReader::iter(path).map_err(|e| ReplayError::SeedSource {
        path: path.display().to_string(),
        source: e,
    })?;
    Ok(iter.filter_map(Result::ok).collect())
}

/// The `source_transcript` a transcript's events reference, if resolving it
/// requires reading another file — mirrors `reconstruct_with`'s own
/// `(inline, source_transcript)` match so the phase-1 walk and phase-2 fold
/// agree on when a hop is needed:
/// - an inline seed (`messages: Some(_)`) needs no further resolution,
///   regardless of `source_transcript` — inline always wins, exactly as
///   `reconstruct_with` does;
/// - `(None, Some(src))` is a real reference to walk to;
/// - `(None, None)` (malformed but tolerated) resolves to an empty seed
///   in-place, no walk needed.
///
/// Assumes at most one `Seed` event per transcript (the writer's contract:
/// "Stored ONCE, not re-embedded per turn"), so the first one found decides
/// the whole file.
fn seed_reference(events: &[Event]) -> Option<String> {
    events.iter().find_map(|ev| match ev {
        Event::Seed {
            source_transcript,
            messages,
            ..
        } => match (messages, source_transcript) {
            (Some(_), _) => None,
            (None, Some(src)) => Some(src.clone()),
            (None, None) => None,
        },
        _ => None,
    })
}

fn reconstruct_with(
    events: &[Event],
    resolve: &mut dyn FnMut(&str) -> Result<Vec<Message>, ReplayError>,
) -> Result<Vec<Message>, ReplayError> {
    let mut messages: Vec<Message> = Vec::new();
    let mut accum = TurnAccum::default();
    // A `Recovery { merge_into_previous }` was seen: the next kept turn's
    // assistant content joins the previous assistant message.
    let mut merge_next = false;
    let mut note_owner: Option<(&str, &str)> = None;
    let mut notes_seen = false;
    let mut note_owner_ambiguous = false;

    for ev in events {
        match ev {
            Event::RunStart {
                run_id,
                workspace_id,
                ..
            } => {
                note_owner_ambiguous |= note_owner.is_some();
                note_owner = Some((run_id.as_str(), workspace_id.as_str()));
            }
            Event::Seed {
                sha256,
                source_transcript,
                messages: inline,
                ..
            } => {
                let seed: Vec<Message> = match (inline, source_transcript) {
                    (Some(m), _) => serde_json::from_value(m.clone()).map_err(ReplayError::Seed)?,
                    (None, Some(src)) => {
                        let resolved = resolve(src)?;
                        // Verify the chain instead of trusting it.
                        if crate::runner::seed_sha256(&resolved) != *sha256 {
                            return Err(ReplayError::SeedHashMismatch { path: src.clone() });
                        }
                        resolved
                    }
                    (None, None) => Vec::new(), // malformed but tolerated: empty seed
                };
                messages = seed;
            }
            Event::UserMessage { content } => crate::runner::push_user_turn(&mut messages, content),
            Event::Unknown { tag, data } if tag == "project_notes" => {
                let notes: crate::project_notes::PreparedProjectNotes =
                    serde_json::from_value(data.clone())
                        .map_err(|e| ReplayError::ProjectNotes(e.to_string()))?;
                notes.validate().map_err(ReplayError::ProjectNotes)?;
                if notes_seen
                    || note_owner_ambiguous
                    || note_owner != Some((notes.run_id.as_str(), notes.frozen.project_id.as_str()))
                {
                    return Err(ReplayError::ProjectNotes(
                        "Prepared notes do not belong to this recorded run".into(),
                    ));
                }
                notes_seen = true;
                crate::runner::push_user_turn(&mut messages, &notes.input);
            }
            Event::Compaction { messages: m, .. } => {
                messages = serde_json::from_value(m.clone()).map_err(ReplayError::Compaction)?;
            }
            Event::Thinking {
                text,
                provider,
                model,
                raw,
            } => {
                accum.assistant_blocks.push(ContentBlock::Reasoning {
                    text: text.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    raw: raw.clone(),
                });
            }
            Event::AssistantMessage { content, .. } => {
                // v1 wrote a synthetic empty-content message to carry
                // thinking on tool-only turns; the model never saw an empty
                // text block, so skip those.
                if !content.is_empty() {
                    accum.assistant_blocks.push(ContentBlock::Text {
                        text: content.clone(),
                    });
                }
            }
            Event::ToolCall {
                call_id,
                tool,
                input,
            } => {
                accum.assistant_blocks.push(ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: tool.clone(),
                    input: input.clone(),
                });
                accum.call_order.push(call_id.clone());
            }
            // A block with no event of its own (a server-side `fallback`
            // boundary, an `unknown` block) joins the assistant message at
            // its position, as the runner kept it. An abandoned block (from
            // before a mid-output fallback) never joined the conversation.
            Event::AssistantBlock {
                abandoned: true, ..
            } => {}
            Event::AssistantBlock { block, .. } => {
                accum.assistant_blocks.push(
                    serde_json::from_value(block.clone()).map_err(ReplayError::AssistantBlock)?,
                );
            }
            Event::ToolResult {
                call_id,
                output,
                error,
                ..
            } => {
                accum
                    .results
                    .insert(call_id.clone(), (output.clone(), error.clone()));
            }
            Event::TurnEnd {
                discarded: true, ..
            } => accum.discard(),
            Event::TurnEnd { .. } => {
                accum.flush_into(&mut messages, merge_next);
                merge_next = false;
            }
            Event::Recovery {
                merge_into_previous: true,
                ..
            } => merge_next = true,
            // A collector's `once` injection joined the conversation here,
            // framed as the runner framed it (spec F1a §6). An `every_turn`
            // one was sent with that turn's request only.
            Event::Injected {
                source,
                kind,
                cadence,
                content,
                ..
            } if cadence == crate::collector::Cadence::Once.as_str() => {
                messages.push(crate::collector::wrap_for(kind, source, content));
            }
            // Non-conversation events.
            Event::TurnStart { .. }
            | Event::AssistantDelta { .. }
            | Event::ThinkingDelta { .. }
            | Event::FileEdit { .. }
            | Event::CommandRun { .. }
            | Event::ActionEmitted { .. }
            | Event::GateRequested { .. }
            | Event::Usage { .. }
            | Event::RunComplete { .. }
            | Event::ToolAudit { .. }
            | Event::ToolGrant { .. }
            | Event::SkillIndex { .. }
            | Event::SkillLoad { .. }
            | Event::NetFlow { .. }
            | Event::Notice { .. }
            | Event::Outcome { .. }
            | Event::Recovery { .. }
            | Event::Message { .. }
            | Event::Injected { .. }
            | Event::ToolApproval { .. }
            | Event::Unknown { .. } => {}
        }
    }
    // No trailing flush: a turn without TurnEnd was never committed by the
    // runner either.
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{run_agent, tests::opts_for, MockProvider, ScriptedTurn};
    use rupu_providers::types::{ContentBlock, Message, StopReason};

    #[test]
    fn loaded_skills_fold_latest_per_name_skipping_preload() {
        let load = |name: &str, hash: &str, via: &str| Event::SkillLoad {
            name: name.into(),
            layer: "global".into(),
            content_hash: hash.into(),
            base_dir: String::new(),
            via: via.into(),
        };
        let got = loaded_skills(&[
            load("a", "1", "model"),
            load("p", "9", "preload"),
            load("b", "2", "model"),
            load("a", "3", "reattach"),
        ]);
        assert_eq!(
            got,
            vec![
                crate::LoadedSkill {
                    name: "b".into(),
                    content_hash: "2".into()
                },
                crate::LoadedSkill {
                    name: "a".into(),
                    content_hash: "3".into()
                },
            ]
        );
    }

    /// A failed run's transcript replays to exactly the conversation
    /// `run_agent_full` hands back, so a session can seed from it; anything
    /// else (another conversation, a missing file) does not.
    #[tokio::test]
    async fn a_failed_runs_transcript_replays_to_its_exit_messages() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().join("failed.jsonl");
        let provider = MockProvider::new(vec![ScriptedTurn::ProviderError("boom".into())]);
        let mut opts = opts_for(Box::new(provider), tmp.path(), t.clone());
        opts.prompt.initial_messages = vec![Message::user("first"), Message::assistant("ack")];
        opts.prompt.message = "second".into();
        let exit = crate::runner::run_agent_full(opts).await;
        assert!(exit.result.is_err());
        assert_eq!(exit.messages.len(), 3, "{:?}", exit.messages);
        assert!(replays_to(&t, &exit.messages));
        assert!(!replays_to(&t, &exit.messages[..2]));
        assert!(!replays_to(
            &tmp.path().join("missing.jsonl"),
            &exit.messages
        ));
    }

    fn reasoning(text: &str) -> ContentBlock {
        ContentBlock::Reasoning {
            text: Some(text.into()),
            provider: "mock".into(),
            model: "mock-1".into(),
            raw: serde_json::json!({"type":"thinking","thinking": text, "signature":"sig-abc"}),
        }
    }

    fn read_events(path: &std::path::Path) -> Vec<rupu_transcript::Event> {
        rupu_transcript::JsonlReader::iter(path)
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    }

    #[tokio::test]
    async fn round_trip_reasoning_and_tool_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript_path = tmp.path().join("run.jsonl");
        let provider = MockProvider::new(vec![
            ScriptedTurn::AssistantBlocks {
                content: vec![
                    reasoning("pick a tool"),
                    ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "no_such_tool".into(),
                        input: serde_json::json!({"q": 1}),
                    },
                ],
                stop: StopReason::ToolUse,
            },
            ScriptedTurn::AssistantBlocks {
                content: vec![
                    reasoning("summarize"),
                    ContentBlock::Text {
                        text: "done".into(),
                    },
                ],
                stop: StopReason::EndTurn,
            },
        ]);
        // Same opts constructor the runner tests use; it hardcodes the user
        // turn as "test prompt".
        let opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        run_agent(opts).await.expect("run completes");

        let rebuilt = reconstruct_messages(&read_events(&transcript_path)).expect("reconstruct");
        let expected: Vec<Message> = vec![
            Message::user("test prompt"),
            Message {
                role: rupu_providers::types::Role::Assistant,
                content: vec![
                    reasoning("pick a tool"),
                    ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "no_such_tool".into(),
                        input: serde_json::json!({"q": 1}),
                    },
                ],
            },
            Message {
                role: rupu_providers::types::Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "c1".into(),
                    content: "error: unknown tool: no_such_tool\n".into(),
                    is_error: true,
                }],
            },
            Message {
                role: rupu_providers::types::Role::Assistant,
                content: vec![
                    reasoning("summarize"),
                    ContentBlock::Text {
                        text: "done".into(),
                    },
                ],
            },
        ];
        assert_eq!(
            serde_json::to_value(&rebuilt).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "transcript must rebuild the exact conversation, raw signatures included"
        );
    }

    #[tokio::test]
    async fn round_trip_preserves_seed_and_redacted_thinking() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript_path = tmp.path().join("run.jsonl");
        let seed = vec![
            Message::user("earlier"),
            Message {
                role: rupu_providers::types::Role::Assistant,
                content: vec![
                    ContentBlock::Reasoning {
                        text: None, // redacted
                        provider: "mock".into(),
                        model: "mock-1".into(),
                        raw: serde_json::json!({"type":"redacted_thinking","data":"opaque"}),
                    },
                    ContentBlock::Text {
                        text: "noted".into(),
                    },
                ],
            },
        ];
        let provider = MockProvider::new(vec![ScriptedTurn::AssistantBlocks {
            content: vec![ContentBlock::Text { text: "ok".into() }],
            stop: StopReason::EndTurn,
        }]);
        let mut opts = opts_for(Box::new(provider), tmp.path(), transcript_path.clone());
        opts.prompt.initial_messages = seed.clone();
        run_agent(opts).await.expect("run completes");

        let rebuilt = reconstruct_messages(&read_events(&transcript_path)).unwrap();
        assert_eq!(
            serde_json::to_value(&rebuilt[..2]).unwrap(),
            serde_json::to_value(&seed).unwrap(),
            "inline seed must survive the transcript byte-exact, redacted raw included"
        );
    }

    #[tokio::test]
    async fn referenced_seed_chain_resolves_and_verifies_hash() {
        let tmp = tempfile::tempdir().unwrap();

        // Turn 1: a fresh run, its own transcript.
        let t1 = tmp.path().join("turn1.jsonl");
        let p1 = MockProvider::new(vec![ScriptedTurn::AssistantBlocks {
            content: vec![
                reasoning("first"),
                ContentBlock::Text {
                    text: "hello".into(),
                },
            ],
            stop: StopReason::EndTurn,
        }]);
        run_agent(opts_for(Box::new(p1), tmp.path(), t1.clone()))
            .await
            .expect("turn 1 completes");
        let turn1_convo = reconstruct_transcript(&t1).expect("turn 1 reconstructs");

        // Turn 2: seeded BY REFERENCE to turn 1's transcript — no re-embed.
        let t2 = tmp.path().join("turn2.jsonl");
        let p2 = MockProvider::new(vec![ScriptedTurn::AssistantBlocks {
            content: vec![ContentBlock::Text {
                text: "again".into(),
            }],
            stop: StopReason::EndTurn,
        }]);
        let mut opts = opts_for(Box::new(p2), tmp.path(), t2.clone());
        opts.prompt.initial_messages = turn1_convo.clone();
        opts.prompt.seed_source = Some(t1.clone());
        run_agent(opts).await.expect("turn 2 completes");

        // The seed is a reference, not a copy.
        let seed_ev = read_events(&t2).into_iter().find_map(|e| match e {
            rupu_transcript::Event::Seed {
                source_transcript,
                messages,
                ..
            } => Some((source_transcript, messages)),
            _ => None,
        });
        let (src, inline) = seed_ev.expect("turn 2 has a seed event");
        assert_eq!(src.as_deref(), Some(t1.display().to_string().as_str()));
        assert!(
            inline.is_none(),
            "referenced seed must not re-embed the messages"
        );

        // Chain-resolved reconstruction yields the full conversation.
        let full = reconstruct_transcript(&t2).expect("chain resolves");
        assert_eq!(
            serde_json::to_value(&full[..turn1_convo.len()]).unwrap(),
            serde_json::to_value(&turn1_convo).unwrap()
        );
        assert!(
            full.len() > turn1_convo.len(),
            "turn 2's own messages follow the seed"
        );

        // The pure entrypoint refuses to guess.
        assert!(matches!(
            reconstruct_messages(&read_events(&t2)),
            Err(ReplayError::SeedUnresolved { .. })
        ));

        // Tampering with the source is caught, never silently absorbed.
        std::fs::write(&t1, "").unwrap();
        assert!(matches!(
            reconstruct_transcript(&t2),
            Err(ReplayError::SeedHashMismatch { .. }) | Err(ReplayError::SeedSource { .. })
        ));
    }

    /// Regression for a reviewer-reproduced CRITICAL: a transcript whose own
    /// `Seed.source_transcript` points at itself used to recurse forever
    /// (each hop re-entering the reconstruction function), blowing the
    /// thread stack (SIGABRT in a debug build, the profile `cargo test`
    /// itself uses) long before `MAX_SEED_CHAIN_DEPTH` could return
    /// `SeedChainTooDeep`. The fix walks the chain in a loop with a
    /// visited-paths set, so this must come back as a clean `Err`, not a
    /// crash — a `#[test]` that panics via `SIGABRT` fails the whole test
    /// binary run rather than reporting a single failed test, so if this
    /// regresses, expect the harness itself to abort here.
    #[test]
    fn self_referencing_seed_chain_errors_instead_of_crashing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("self.jsonl");
        let mut w = rupu_transcript::JsonlWriter::create(&path).unwrap();
        w.write(&rupu_transcript::Event::Seed {
            message_count: 0,
            sha256: "0".repeat(64),
            source_transcript: Some(path.display().to_string()),
            messages: None,
        })
        .unwrap();
        w.flush().unwrap();

        let err =
            reconstruct_transcript(&path).expect_err("self-reference must error, not hang/crash");
        assert!(
            matches!(
                err,
                ReplayError::SeedChainCycle { .. } | ReplayError::SeedChainTooDeep
            ),
            "expected a chain-cycle/too-deep error, got {err:?}"
        );
    }

    /// Same regression, two files: A's seed references B, B's seed
    /// references A. The recursive implementation alternated stack frames
    /// between the two `reconstruct_transcript_at_depth` calls forever;
    /// the iterative walk's visited set catches the repeat the second time
    /// `a.jsonl` is revisited.
    #[test]
    fn two_file_seed_cycle_errors_instead_of_crashing() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.jsonl");
        let b = tmp.path().join("b.jsonl");

        let mut wa = rupu_transcript::JsonlWriter::create(&a).unwrap();
        wa.write(&rupu_transcript::Event::Seed {
            message_count: 0,
            sha256: "0".repeat(64),
            source_transcript: Some(b.display().to_string()),
            messages: None,
        })
        .unwrap();
        wa.flush().unwrap();

        let mut wb = rupu_transcript::JsonlWriter::create(&b).unwrap();
        wb.write(&rupu_transcript::Event::Seed {
            message_count: 0,
            sha256: "0".repeat(64),
            source_transcript: Some(a.display().to_string()),
            messages: None,
        })
        .unwrap();
        wb.flush().unwrap();

        let err = reconstruct_transcript(&a).expect_err("A→B→A must error, not hang/crash");
        assert!(
            matches!(
                err,
                ReplayError::SeedChainCycle { .. } | ReplayError::SeedChainTooDeep
            ),
            "expected a chain-cycle/too-deep error, got {err:?}"
        );
    }

    /// Recover-on-interrupt spec §1: a non-empty `user_message` that follows a
    /// seed ending in a user turn joins that turn instead of becoming a second
    /// consecutive user message — and replay rebuilds exactly what was sent.
    #[tokio::test]
    async fn a_user_message_after_a_seed_ending_in_a_user_turn_merges_into_it() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("merge.jsonl");
        let seed = vec![
            Message::user("summarise notes.txt"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({ "path": "notes.txt" }),
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "alpha\nbeta".into(),
                    is_error: false,
                }],
            },
        ];
        let provider =
            crate::runner::CapturingMockProvider::new(vec![ScriptedTurn::AssistantText {
                text: "summary done".into(),
                stop: StopReason::EndTurn,
                input_tokens: 1,
                output_tokens: 1,
            }]);
        let captured = provider.captured.clone();
        let mut opts = opts_for(Box::new(provider), tmp.path(), transcript.clone());
        opts.prompt.initial_messages = seed.clone();
        opts.prompt.message = "you were interrupted".into();
        run_agent(opts).await.unwrap();

        let mut expected = seed;
        expected[2].content.push(ContentBlock::Text {
            text: "you were interrupted".into(),
        });
        let sent = captured.lock().unwrap()[0].messages.clone();
        assert_eq!(
            serde_json::to_value(&sent).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "the note must join the trailing user turn, not follow it"
        );

        expected.push(Message::assistant("summary done"));
        let replayed = reconstruct_transcript(&transcript).unwrap();
        assert_eq!(
            serde_json::to_value(&replayed).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "replay must rebuild exactly what the runner sent"
        );
    }

    fn turn_end(discarded: bool) -> Event {
        Event::TurnEnd {
            turn_idx: 0,
            tokens_in: None,
            tokens_out: None,
            stop_reason: None,
            response_id: None,
            discarded,
            stop: None,
        }
    }

    fn assistant(text: &str) -> Event {
        Event::AssistantMessage {
            content: text.into(),
            thinking: None,
        }
    }

    fn recovery(merge_into_previous: bool) -> Event {
        Event::Recovery {
            outcome_id: "oc_1".into(),
            rung: 0,
            action: rupu_transcript::RecoveryAction::Continued,
            attempt: Some(1),
            budget: Some(5),
            provider: None,
            model: None,
            reason: None,
            merge_into_previous,
            continues_output: true,
        }
    }

    fn text(t: &str) -> ContentBlock {
        ContentBlock::Text { text: t.into() }
    }

    #[test]
    fn a_discarded_turn_is_dropped() {
        let events = vec![
            Event::UserMessage {
                content: "go".into(),
            },
            assistant("refused partial"),
            turn_end(true),
            assistant("answer"),
            turn_end(false),
        ];
        let rebuilt = reconstruct_messages(&events).unwrap();
        assert_eq!(
            serde_json::to_value(&rebuilt).unwrap(),
            serde_json::to_value(vec![
                Message::user("go"),
                Message {
                    role: rupu_providers::types::Role::Assistant,
                    content: vec![text("answer")],
                },
            ])
            .unwrap()
        );
    }

    #[test]
    fn merge_into_previous_joins_the_next_kept_turn_and_only_that_one() {
        let events = vec![
            Event::UserMessage {
                content: "go".into(),
            },
            assistant("a"),
            turn_end(false),
            recovery(true),
            // A discarded turn in between keeps the merge pending.
            assistant("dropped"),
            turn_end(true),
            assistant("b"),
            turn_end(false),
            Event::UserMessage {
                content: "more".into(),
            },
            assistant("c"),
            turn_end(false),
        ];
        let rebuilt = reconstruct_messages(&events).unwrap();
        assert_eq!(
            serde_json::to_value(&rebuilt).unwrap(),
            serde_json::to_value(vec![
                Message::user("go"),
                Message {
                    role: rupu_providers::types::Role::Assistant,
                    content: vec![text("a"), text("b")],
                },
                Message::user("more"),
                Message {
                    role: rupu_providers::types::Role::Assistant,
                    content: vec![text("c")],
                },
            ])
            .unwrap()
        );
    }

    #[test]
    fn a_recovery_without_merge_changes_nothing() {
        let events = vec![
            Event::UserMessage {
                content: "go".into(),
            },
            assistant("a"),
            turn_end(false),
            recovery(false),
            Event::UserMessage {
                content: "continue".into(),
            },
            assistant("b"),
            turn_end(false),
        ];
        assert_eq!(reconstruct_messages(&events).unwrap().len(), 4);
    }

    /// `assistant_block` events fold into the assistant message at their
    /// position; an abandoned one is skipped; a discarded turn drops them
    /// with the rest of its content.
    #[test]
    fn assistant_blocks_fold_in_position_and_abandoned_ones_are_skipped() {
        let fallback = ContentBlock::Fallback {
            from_model: "model-a".into(),
            to_model: "model-b".into(),
        };
        let unknown = ContentBlock::Unknown {
            provider: Some("anthropic".into()),
            raw: serde_json::json!({"type": "lantern_note"}),
        };
        let block = |b: &ContentBlock, abandoned: bool| Event::AssistantBlock {
            block: serde_json::to_value(b).unwrap(),
            abandoned,
        };
        let abandoned_call = ContentBlock::ToolUse {
            id: "c0".into(),
            name: "bash".into(),
            input: serde_json::json!({}),
        };
        let events = vec![
            Event::UserMessage {
                content: "go".into(),
            },
            assistant("before"),
            block(&abandoned_call, true),
            block(&fallback, false),
            block(&unknown, false),
            assistant("after"),
            turn_end(false),
            // A discarded turn's blocks go with it.
            block(&fallback, false),
            turn_end(true),
        ];
        let rebuilt = reconstruct_messages(&events).unwrap();
        assert_eq!(
            serde_json::to_value(&rebuilt).unwrap(),
            serde_json::to_value(vec![
                Message::user("go"),
                Message {
                    role: rupu_providers::types::Role::Assistant,
                    content: vec![text("before"), fallback, unknown, text("after")],
                },
            ])
            .unwrap()
        );
    }

    #[test]
    fn a_malformed_assistant_block_is_an_error() {
        let events = vec![
            Event::AssistantBlock {
                block: serde_json::json!({"type": "fallback", "from_model": 3}),
                abandoned: false,
            },
            turn_end(false),
        ];
        assert!(matches!(
            reconstruct_messages(&events),
            Err(ReplayError::AssistantBlock(_))
        ));
    }
}

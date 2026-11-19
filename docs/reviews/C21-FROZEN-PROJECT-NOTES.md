# C21 — Explicit frozen project context on an existing local session

Baseline: backend `103d55571212c301e7ed36ee25101cf0a84c7cc1`, with the separately preserved `rupu-project-notes` domain commit. This slice does not implement initial-session attachments or remote forwarding.

## Contract

`POST /api/sessions/:id/send?host=local` optionally accepts:

```json
{"prompt":"Review the implementation","project_notes":{"project_id":"ws_example","notes":[{"note_id":"note_example","expected_revision":1}]}}
```

The sender advertises `session.project_notes.v1` only when its installed adapter accepts this contract. The agent retrieval feature is separate. Unknown/legacy senders and remote note-bearing sends fail with 501 before submission; malformed selections and authoritative local preparation failures use the existing readable 400 send-refusal path. Notes still require a prompt or invoked skill; an attachment alone is not an instruction to execute.

The subprocess adapter passes one typed JSON argument through `RunArgv` and Clap, with no shell. The CLI resolves the session's registered workspace and exact canonical path; a mismatching requested project is refused. The domain freezes 1–16 current, nonarchived, expected revisions, at most 128 KiB of source bodies. The escaped reference-data input has a separate 256 KiB limit, checked before any worker admission or queued turn is created. Per-note/store limits remain the domain's responsibility.

An accepted request records the immutable snapshot under queue version 6. Older workers refuse it rather than silently omit notes. Empty-note requests retain their prior version selection. A later note edit does not rewrite an accepted queued turn; a newly submitted stale selection fails. Before external assembly and again before provider construction, the actual session project/registry/path is rechecked against the frozen owner. A reassigned session cannot consume the old project's pending notes. Customer changes do not move ownership.

## Transcript and replay

`UserMessage` retains only the original prompt/normal skill content. The runner appends note reference text as user context and emits one `project_notes` extension event with schema version 1, `phase: prepared`, host `local`, session/run/project identity, canonical project binding, full note revisions/hashes/source/content, aggregate bytes and exact derived input. This means **prepared input**, not provider consumption or a successful answer. Failed unstarted runs can also retain this preparation evidence.

The model input frames quoted note bodies as reference data, never as system instructions. The native renderer can show titles/revisions and expandable Markdown from the structured fields without a second full prompt dump. Replay validates the snapshot, hashes, exact derived input, surrounding RunStart run/project and a single notes event, then restores that same user context. RunStart does not carry a session ID in the current schema; session ownership is established by the producer's exact queued session and registry checks, while replay independently binds the run and project.

Historical snapshots do not reread or depend on the current note store. Reversible archive and revision history remain domain operations.

## Verification boundary

Authored tests cover strict references, source and escaped input bounds, serde/event/replay round trips, foreign/duplicate/altered replay, queue version preservation, a later edit retaining accepted bytes, stale selections, project reassignment, argv quoting, and unsupported local/remote refusal before sender invocation. Root runs compilation and tests after integrating the original lane commits. This lane performs no builds, service launches, provider calls, credential access, GUI interaction, publication or release. Native and real cross-session model-use acceptance remain open; this is not J04 closure.

A scripted capturing-provider integration test in `rupu-agent/tests/it/project_notes.rs` exercises the real runner: it asserts one exact supplied-context block, the unchanged operator UserMessage, one matching prepared event, replay parity, and zero provider requests for foreign run/project or over-budget input. This is authored local test coverage, not an executed result until central verification.

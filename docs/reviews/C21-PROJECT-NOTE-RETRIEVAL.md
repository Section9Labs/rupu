# C21 — Root-session project note retrieval

Baseline: `103d55571212c301e7ed36ee25101cf0a84c7cc1`. The shared `rupu-project-notes` domain is a separate original-history dependency. No service, credential, GUI or provider was used in this contribution lane.

## Contract

`project.notes.list` and `project.notes.read` are read-effect catalog tools built through the existing `SessionReadPort`. They are available only when an exact bound service and grant are both present. The runtime assembler already removes that service from non-session and child launches. The runtime checks the exact session surface, root run, workspace, pinned roots and recorded run prologue on every call.

Note retrieval additionally re-reads the current session assignment and registered project binding with bounded, no-follow file opens before and after the domain operation. A changed project ID/path, a non-builtin session, foreign turn, missing ownership record, symlink or duplicate JSON key fails closed. There is no model-supplied project/path/host, global CP forwarding or implicit import of `.rupu/memory`.

- List: bounded offset/limit/query, active notes only; catalog records never imply content retrieval.
- Read: exact `note_id` plus positive `expected_revision`. Uses domain `read_current`, so changed and archived notes are refused instead of silently returning another revision. Ordinary tool results retain exact note content, revision and hash. The read result has a 512 KiB serialized bound so a valid 64 KiB note survives worst-case JSON escaping; other observation tools keep their existing 128 KiB bound.
- Successful wrapper: `schema_version:1`, `host_id:"local"`, `session_id`, `run_id`, `workspace_id`, `result` (domain DTO). List evidence is `saved_note_catalog`; read evidence is `retrieved_note_revision`, with `content_role:"project_context"`.
- Content remains supplied context, never elevated instructions. Tool call/result events provide actual retrieval provenance. Saved notes and listed titles are not proof that a provider received their content.

## Compatibility

New builtin sessions freeze `scoped_reads_version:2` and preset `rupu-session-tools-v3`. Version 1 preserves its original four readers. Legacy wildcards cannot acquire note readers; an explicit name in a deliberate settings revision may opt in. Unknown reader versions fail closed, and explicit empty selections remain empty.

Host capability `session.project_note_reads.v1` requires the actual supporting builtin starter. It is separate from the domain HTTP capability `project.notes.v1` and frozen-send capability `session.project_notes.v1`. Older starters retain the v1 reader plan and v2 preset; planning must not advertise notes the worker cannot provide.

## Validation

Authored tests cover two root sessions reading the same stored project revision with distinct call provenance; no content in catalog rows; stale/archive refusals; session reassignment, registry rebind and foreign/child ownership; missing/symlinked ownership records; strict tool arguments and missing service; explicit-versus-wildcard compatibility; descriptor/service/body accounting; capability planning with and without an actual supporting worker.

Scoped Rust formatting and `git diff --check` pass. Compiled tests are pending central integration with the domain dependency. Real provider retrieval, native projection, remote support and complete J04 acceptance remain unverified. No automatic notes injection, note mutation tool or cross-project read grant was added.

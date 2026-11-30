# Managed process identity and the remaining drain contract

Baseline: `59fa574f5c8afbaa6ac1ececf67de0d98f31ff53`.

## Implemented prerequisite

A supervised desktop launch now carries its validated bootstrap UUID into `AppState`. Its authenticated `/api/host/info` response includes an optional `managed_runtime` object and advertises `runtime.managed_process_identity.v1`:

```json
{
  "schema": "rupu.managed_process_identity.v1",
  "launch_id": "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
  "pid": 12345,
  "scope": "control_plane_process",
  "execution_ownership": "not_recorded",
  "drain": "unavailable"
}
```

The PID is the serving process's actual PID. The launch UUID retains the exact bootstrap/header spelling. The field and feature are absent on ordinary servers. The existing `/healthz` headers retain their behavior. No token, workspace path, worker PID, shutdown authority or complete-work count is exposed. Consumers must still bind the response to the authenticated selected endpoint and original saved launch; this identity is not proof that a worker belongs to that app.

No drain or shutdown endpoint is added. The process-only capability must never enable an all-work stop button.

## Why enumerating current records cannot prove ownership

Before this change, the managed UUID existed only inside `serve_on_with_presentation`'s `/healthz` header middleware (`crates/rupu-cp/src/lib.rs`). Session, workflow and Agentiflow records do not contain that identity. A shared global directory can contain work created before this CP, by a CLI, by another CP, by cron, or by a detached worker. An empty or truncated list is not an idle proof. Parent PID membership is insufficient after detachment, process exit or PID reuse.

An HTTP-only admission fence also cannot make a complete drain claim. The same API router is invoked in process by operator MCP, while CP resume and background loops launch work without entering that HTTP middleware. Existing warm session workers can accept turns after the server that started them exits.

## Existing safe controls

- `POST /api/sessions/:id/commands` with `/cancel` requires `expected_run_id`; `session_commands.rs` checks cooperative cancellation support and requests a safe-boundary stop. Request acceptance is not a terminal outcome.
- `POST /api/sessions/:id/stop` ends a session worker through `SessionMutator`; it is a different action from cancelling only its active turn.
- `POST /api/runs/:id/cancel` uses the workflow run store's cancellation semantics. It is not a general session or Agentiflow control.
- Agentiflow graceful stop is queued to its coordinator; a dead recorded coordinator is refused. Its immediate stop is a distinct operation.

A native review may list explicitly scoped sessions and request exact-run cancellation, then observe those exact runs. It must state that workflows, Agentiflows and other detached work are outside that review. Stopping the CP alone does not stop these workers.

## Required next implementation, in dependency order

1. **Persistent producer provenance.** Mint a durable managed-instance identity distinct from the per-process bootstrap UUID; record accepted root launch intent and resulting execution identity before returning success. Bind the project, global directory, source generation, launch identity and exact root kind. Retain unfinished/ambiguous launch intents after crashes. Existing and externally started work remains unowned; do not retroactively adopt it.
2. **Every producer participates.** Propagate that root identity through the session starter/sender (including warm worker reuse), workflow launcher and resume/retry worker, Agentiflow launcher, standalone agent launcher, cron/event tick, autoflow reconciler/cycles, and descendant launcher. Refuse an ownership claim when any path cannot preserve it. The important CLI adapters are `cp_session_starter.rs`, `cp_session_sender.rs`, `cp_launcher.rs`, `cp_agent_launcher.rs`, `cp_agentiflow_launcher.rs`; detached and scheduled paths are also in `cmd/cp.rs`, `cmd/cron.rs`, `cmd/autoflow_runtime.rs`, and `rupu-launch`.
3. **Cross-process admission fence.** Acquire a generation-bound drain lease under a private no-follow store and prevent new owned roots, continuations, retries and scheduler work from passing admission. In-flight launches must publish a resolved or unknown intent before inventory is considered stable. Enforce this in the shared producer/admission layer, not just HTTP handlers. Refreshing or reopening the native app must not release the fence accidentally.
4. **Bounded immutable inventory.** Return explicit scope and completeness, root/descendant ownership, source revisions, active and unknown records, and a snapshot-bound cursor. A capped scan cannot claim `idle`. Archive, remote, legacy or malformed records are named as outside scope or unresolved; they are never stopped by inference.
5. **Reviewed exact actions and receipts.** A drain request binds the reviewed generation and exact execution identities, uses existing per-kind cooperative controls, and journals each acceptance/uncertainty. No ambiguous mutation is repeated automatically. Observe terminal results independently. A timeout leaves a recoverable drain review, not a success state.
6. **Service stop at the final fence.** Only after all owned producers are fenced, launch intents reconciled and owned work is observed quiescent may the app offer stopping that same managed CP. Keep external/remote work untouched and state its scope. Restore or release admission deliberately on Cancel; use a persistent reconciliation rule if either process crashes.

A capability such as `runtime.owned_drain.v1` must be advertised only after all these producers and recovery paths are covered. This document does not reserve that name or claim implementation.

## Acceptance required for the full contract

Exercise CP replacement during drain, warm workers from an earlier launch, concurrent external CLI work in the same home, late children and retries, cron tick crossing the fence, incomplete launch receipts, PID reuse, stale snapshot requests, truncated inventory, unreadable owner records, provider hangs, and native restart after an accepted or ambiguous cancellation. Verify that only exact owned execution is acted upon, that unknown work prevents an all-clear, and that every released fence can admit work again without duplicating prior mutations.

The identity prerequisite has focused tests for UUID bounds, exact identity/PID, ordinary-server absence, and authenticated metadata without credential disclosure. These tests are authored but not yet executed in this lane; central integration owns the Cargo run to avoid duplicate cold builds. Scoped formatting and whitespace checks pass. No service or live execution is mutated by this change. The full owned drain remains unimplemented.

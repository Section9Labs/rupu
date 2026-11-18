# Managed local work admission and drain

This protocol separates the identity of an app-started control-plane process
from the work it has durably admitted. It is not a machine-wide process killer.
The original `runtime.managed_process_identity.v1` capability still proves only
process identity. No client may infer execution ownership from that capability,
a PID, a process group, an environment variable, or a matching run name.

## Ownership and publication

An authenticated managed bootstrap activates a durable instance under its exact
canonical Rupu storage root. Every launch receives a generation. Restarting the
control plane preserves older open generations so already-running work may
continue; an explicit admission fence closes every existing generation. A new
launch does not reopen a previously fenced generation.

A producer publishes an immutable owner stamp and unresolved intent before
acknowledging work. The cross-process journal lease covers admission through
queue or process publication. Abandoning an arbitrary future does not establish
a terminal outcome. Audited local coordinator wrappers can observe their own
termination by destroying the entire inner future before finalizing their exact
receipt; independently admitted work remains unresolved. Process exit,
execution return, model completion, and a
queued cancellation are distinct observations. Descendants retain their own
intents, so observing a parent process exit never proves its descendants ended.

Warm workers have no process-wide ownership. Each queued turn records its own
classification and, when managed, an exact stamp. Execution explicitly scopes
that turn to its owner or to no owner. New provenance-bearing requests require
queue version 5; session records require version 9. Old records remain unknown.
A later session schema upgrade does not reclassify historical turns.

Storage roots are recorded before execution, including destinations that are
not registered workspaces. Actual workflow and Agentiflow entry writes a
bounded `managed-execution.json` sidecar. Continuation validates that exact
sidecar and journal proof; a legacy run cannot be adopted merely by resuming it.

## Operator routes

These routes are excluded from the operator MCP catalog. They require a
loopback, authenticated, app-started runtime with a matching producer context.
Mutations additionally require the existing writable-deployment gate.

| Route | Meaning |
| --- | --- |
| `GET /api/managed-runtime/drain` | Bounded journal and storage observation, with exact intent actions and completeness limitations. |
| `POST /api/managed-runtime/drain/fence` | Close admission after checking the reviewed instance, launch, generation, and journal revision. |
| `POST /api/managed-runtime/drain/cancel` | Request cancellation for one exact recorded owner; never signal an arbitrary PID. |
| `GET /api/managed-runtime/drain/intents/:id` | Read an exact retained or archived ownership receipt and, for a terminal workflow execution, its ownership-verified current business status. Missing is unknown, never terminal. |
| `POST /api/managed-runtime/drain/stop` | Request this authenticated service to stop after a complete, revision-bound local drain proof. |

A terminal workflow execution receipt may describe a paused workflow rather
than a cancelled one. Its exact-intent response adds `execution_status`, for
example `{"status":"cancelled","owner_matches":true}`, only after acquiring
the execution lease and strict run-record lock and validating the current
sidecar, archived ownership receipt, recorded storage root and run identity.
The status may also be `paused`, `awaiting_approval`, `completed`, `failed` or
`rejected`. A resumed or live execution, replaced owner, unavailable lock or
missing proof returns HTTP 409: the outcome remains unknown. Nonterminal
execution receipts and other intent kinds omit this optional field.

After an ambiguous parked-workflow cancellation response, read this exact
intent and inspect `execution_status`; the previously terminal journal receipt
alone does not prove cancellation, and the client must not resend the mutation
to resolve the ambiguity.

Mutation binding:

```json
{
  "binding": {
    "expected_instance_id": "managed_...",
    "expected_generation": 1,
    "expected_launch_id": "exact-bootstrap-UUID"
  },
  "expected_revision": 42
}
```

The cancellation body replaces `expected_revision` with the complete reviewed
`owner` object, including its exact intent, parent, continuation, kind and target.
A server with a superseded launch cannot review a newer launch as its own.

Fencing is not completion. Cancellation acknowledgement is not completion.
The response keeps journal completeness, storage observation, producer coverage,
and `safe_to_stop` separate. The isolated acceptance candidate negotiates the
full-drain capability only for an authenticated managed local runtime whose
installed adapters all support the ownership contract. `safe_to_stop` additionally
requires a closed fence and complete current terminal observation. This candidate
must pass the combined producer, cancellation, and actual service-exit checks
before release; enabling it in the candidate does not update an installed service.

## Cancellation and observation

Pending session cancellation and worker dequeue acquire the same ownership
lease. Cancellation leaves an exact tombstone; already-claimed or missing
requests do not count as successful pending cancellation. Tombstone recovery
and terminal projection remain possible after fencing. Active session
cancellation retains the existing exact run identity check.

Actual agent execution monitors exact durable cancellation markers and its
validated ancestor chain. Workflow and Agentiflow cancellation uses their
cooperative boundaries. Offline session compaction is bound to its exact
compaction process and drops its provider future on cancellation, retaining
history. Process shutdown still requires an independent observed process exit.

Agent assembly, admission waiting, and provider execution retain the exact
execution lease until their local future has been destroyed. Builtin MCP calls
and definition generation use the same bounded-lifetime rule, including MCP
cancellation notifications and disconnected request futures. Blocking context
construction carries the exact call owner. Installed custom launch adapters
and MCP catalogs must explicitly support managed admission; an unsupported
adapter blocks the full-drain capability and service-stop action.

Command supervision keeps command status distinct from group termination.
Only the original captured process group is observed, while its unreaped leader
still anchors that group identity. Unsupported observation, permission failures,
missing process metadata, malformed results, deadlines, lost anchors, and
incomplete observations leave an `observation_blocker` on the unresolved receipt.
These reasons do not prove the command is still running or that cleanup failed;
they mean termination has not been established.

The observer enumerates bounded, no-follow local records and recorded storage
roots. Unsafe links, excessive records, unreadable metadata, unresolved intents,
missing legacy ownership, and incomplete scans prevent all-clear. Explicitly
unowned local data is not proof of independent external origin: untyped code can
remove a handoff, so it must not silently disappear from the review. Remote work
is outside the local ownership contract and is never represented as stopped by
stopping this control plane.

## Verification boundary

No real provider calls or production service mutations are needed to qualify
this protocol. Disposable fixtures cover concurrent admission/fence, pending
claim/cancel races, warm-worker owner switching, crash windows, generation
restart, exact continuation, filesystem boundaries, terminal observation,
operator-only routing, and cancelled inference using a mock provider.

Native integration must wait for the negotiated full-drain feature. The stop
route accepts the same exact binding and reviewed revision as fencing. Under
the cross-process journal lease it checks the completed qualification receipt,
closed admission, complete local inventory, and producer coverage before
signalling this process's graceful server-shutdown token. It never sends a
signal to a caller-supplied or remembered PID.

A successful stop acknowledgement contains `shutdown_requested`, `launch_id`
and `generation`; it confirms the request, not process exit. The native client
must observe the original process identity disappear. An HTTP disconnect is
not proof. Streaming response bodies close on shutdown so existing event
subscriptions do not indefinitely prevent graceful exit. An ambiguous stop
request must be observed before any retry.

Large histories are qualified incrementally. Each poll performs bounded work
and exposes `qualification.phase`, progress counts, and a receipt once storage
and immutable terminal proofs are checked. The receipt binds the exact fenced
instance, launch, generation, revision, and root catalog. Filesystem fingerprints
help detect changed evidence; they do not grant ownership or prove that arbitrary
external writers have stopped. Unknown observed local records remain blockers.

Remote execution stays outside local shutdown. Routing names alone are not
remote proof: a named host can resolve to a local transport. Only an exact
resolved remote connector may classify an intent as remote. Local dispatch
coordinators must still terminate, and unknown routing remains unresolved.

The final stop boundary covers the listed managed work, original captured
command groups, independently journaled Rupu descendants, and this service.
Other instances, remote work, and untracked background work may continue. A
command that deliberately escapes its captured process group is not claimed
stopped merely because the original group ended. An observed unknown local
record that may belong to this instance still prevents all-clear.

A completed qualification receipt may remain valid for its exact closed managed
epoch; expiration by time would not strengthen its ownership proof. Journal or
root-catalog changes invalidate it. Parked-workflow business mutations also
explicitly invalidate cached qualification before the next review.

If a crash loses the sole child reaper or the original process-group anchor,
the corresponding receipt stays unresolved. A persisted PID, a completed run
record, or the later absence of the leader cannot reconstruct whole-group
termination. The review reports that uncertainty and refuses automatic service
stop until authoritative evidence is available; it never guesses ownership or
uses a saved PID to kill another process.

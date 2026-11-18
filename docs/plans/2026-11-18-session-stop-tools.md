# Active session Stop and tool outcomes

A session Stop reuses the exact active-turn cancellation token, but carries it separately from workflow pause. Assembly accepts it only for a top-level SessionTurn; workflow steps and child launches cannot inherit it implicitly. The existing expected_run_id check remains the admission boundary. The worker stays alive.

Tools default to FinishBeforeStop. Atomic writes and remote tools finish and preserve their actual result. Bash opts into Interruptible only together with the owned-process cleanup implementation: dropping its invocation stops only its owned shell/process group. This does not promise rollback, completion of external effects, or containment of deliberately escaped processes.

The loop stops provider requests and backoff promptly, skips not-yet-dispatched tools, and pairs every emitted call with a result before ending the session turn. Interrupted calls never trigger automatic recovery or retry. The operator may deliberately submit a new turn after reviewing the effect. Workflow pause continues to finish an in-flight tool.

## Operator evidence

ToolResult.structured has exactly these fields:

```json
{"schema":"tool.interruption.v1","state":"interrupted","side_effects":"unknown","retry":"operator_review_required"}
```

Its error is `tool_interrupted_outcome_unknown`. The paired ToolAudit decision is `interrupted:outcome_unknown`, with blocked=false and original grant metadata retained. The output says that existing changes may remain and need review. Partial output is not invented when the dropped invocation has not returned it.

A call not dispatched after Stop uses state=not_started, side_effects=none, the same schema/retry keys, error=tool_not_dispatched_cancelled and audit decision=not_dispatched:cancelled, blocked=true. This means not started, not permission denied. A cancelled turn ends Aborted with `cancelled by operator` and the existing paused compatibility flag.

## Validation

New tool_stop tests cover opt-in drop, finish-before-stop, pre-dispatch cancellation and distinct tokens. The session_stop integration test executes a real bounded shell mutation, interrupts its wait, preserves the existing file, pairs a subsequent skipped call, and makes any next provider request panic. Existing pause_tests establish that workflow pause retains its previous boundary. All require central Cargo validation; no tests have been run in this checkout. Controlled-provider and real OS process-tree acceptance are owned by the runtime lane, not claimed by this source change.

## Waiting for child runs

`join`, `dispatch {wait:true}`, and synchronous legacy dispatch forms now observe the active-run Stop token only at their wait boundary. A launch already in progress finishes its admission protocol and returns its actual handle. A parallel batch admits no further requests after Stop. Dropping the wait is not proof that child inference or tools stopped: the agent loop then enters its existing exact-parent launcher cleanup. Managed runtime drain remains a separate, individually owned cancellation protocol.

A stopped wait returns error `child_wait_cancelled` and structured schema `tool.child_wait.v1`, with `state: stopped_waiting`, `cleanup: unconfirmed`, `scope: requested_handles` or `all_children_of_run`, `children`, and `not_started`. Child entries preserve the existing ChildStatus JSON shape (`status`, not `state`). Known handles missing from the snapshot retain their identities with `status: unknown`; no terminal state is invented. Parallel requests not admitted carry request_id and name. Previously collected parallel results remain under completed_results. The model conversation also keeps readable child identifiers and collected results, so continuing a conversation does not lose the launched handles.

The ordinary successful/failed legacy result formats remain unchanged. The launcher still owns child cleanup, and its wait-for-safe-boundary grace can outlast the response wait. The UI should show stopping response/child work pending until it has separate terminal evidence. Source tests distinguish wait cancellation from actual cleanup and check a launch race, partial parallel batch, unrelated owner, pre-dispatch Stop and a subsequent independent agent run. Warm-worker survival and real child-process termination require the runtime acceptance harness.

Explicit active-run Stop passes ParentEnd::Stopped to child cleanup, before the compatibility paused flag is considered. SessionLauncher preserves this terminal intent instead of converting it to its usual checkpoint. The next user message therefore restores stopped children as abandoned evidence rather than automatically relaunching them. Ordinary workflow pause, session checkpoint completion, and signal recovery retain their separate continuation semantics. The scheduler regression asserts the exact child run ID reaches ProcessBackend::terminate and no new spawn occurs on the next session turn; this uses a scripted process backend, not real OS termination proof.

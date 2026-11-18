# Bash cleanup retains ownership after shell exit

The isolated controlled-provider acceptance exposed a second cancellation defect: a Bash tool running `sleep 20 & ...; exit 0` timed out, but its background child remained alive after reparenting. The old implementation reaped the shell concurrently with reading inherited pipes. Once reaped, the shell's numeric PID was no longer safe ownership authority, and walking its former process tree could not find the orphan.

## Shared implementation

`rupu-tools::command_process` now owns the process-local command registry previously implemented for workflow `run:` steps. Both Bash tools and workflow commands use the same spawn, output and cleanup implementation. The public API accepts a command to spawn, never a stored or caller-supplied PID.

Each command gets a dedicated process group. Output drains before the direct child is reaped, preserving the actual `Child` and original group identity while descendants hold inherited output pipes. Timeout, output-read failure and dropped futures stop the original group and the still-unreaped direct child. If the direct child changes groups, cleanup does not signal its new group.

The CLI SIGINT/SIGTERM exit hook stops the shared registry before stopping launch-ledger children. Its admission fence covers Bash tools and workflow commands, including when they run in the same worker. Shell environment handling, capture attribution and completion, command events, timeout output, and runner safe-boundary cancellation policy are unchanged. Managed background-job APIs are separate and unchanged.

## Limits

This remains process-local cooperative cleanup. A SIGKILL or crash cannot run its exit hook. Because Bash commands now have dedicated groups, signalling only the dead worker's original group does not contain them. This is a containment regression relative to Bash remaining in the worker's group. `rupu-launch/src/reaper.rs::group_of` checks the run marker only inside the original recorded worker group; it does not discover these new groups. `rupu-launch/src/process.rs::Drop` also escalates only that original group. On macOS, `proc.rs::carries_env` cannot read the environment of protected Apple binaries, so a global marker scan would not close this gap reliably either.

This candidate therefore requires an explicit integration decision or an additional external ownership/supervision mechanism before it can claim equivalent abrupt-stop containment. A parent-held supervisor retaining the command's actual `Child`, watching worker death, and stopping the command group would establish that missing authority; blindly signalling PID records would not. No persistent owned-runtime drain contract is established. Descendants deliberately escaping the assigned group remain outside the cleanup guarantee.

## Validation

The moved registry retains its six real-process ownership regressions, including moved direct children and descendants outliving their group leader. Two additional tests call the actual Bash tool: timeout after shell exit and dropping an in-flight call after independently observing shell exit. Both require the background child to stop. Existing Bash capture, status, environment, descendant timeout and dropped-future tests remain in place.

Scoped formatting and whitespace checks were run. Cargo execution and the isolated controlled-provider replay are delegated to the central integration lane; this source handoff does not claim those checks passed.

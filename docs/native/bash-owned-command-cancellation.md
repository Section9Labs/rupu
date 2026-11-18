# Bash cleanup retains ownership after shell exit

The isolated controlled-provider acceptance exposed a second cancellation defect: a Bash tool running `sleep 20 & ...; exit 0` timed out, but its background child remained alive after reparenting. The old implementation reaped the shell concurrently with reading inherited pipes. Once reaped, the shell's numeric PID was no longer safe ownership authority, and walking its former process tree could not find the orphan.

## Shared implementation

`rupu-tools::command_process` now owns the process-local command registry previously implemented for workflow `run:` steps. Both Bash tools and workflow commands use the same spawn, output and cleanup implementation. The public API accepts a command to spawn, never a stored or caller-supplied PID.

Each command gets a dedicated process group. Output drains before the direct child is reaped, preserving the actual `Child` and original group identity while descendants hold inherited output pipes. Timeout, output-read failure and dropped futures stop the original group and the still-unreaped direct child. If the direct child changes groups, cleanup does not signal its new group.

Normal completion on macOS and Linux also observes direct-child exit with `waitid(WNOWAIT)` before reaping. Once the child has actually exited, cleanup stops remaining members of the original group while its identity is still reserved, then obtains the original exit status through the owned `Child`. This closes the redirected-background-child gap: pipe EOF alone cannot prove the group is empty. A command that closes its pipes but continues computing is allowed to finish; it is not killed merely because output ended.

The Bash schema exposes a captured `command`, with no detached-job option. Shell `&` syntax does not create a persistent managed job: same-group background children stop with the captured call, including when they redirect output. The tool descriptor states this policy. Explicit managed background-job APIs remain unchanged, and deliberately escaped groups remain outside this guarantee.

The CLI SIGINT/SIGTERM exit hook stops the shared registry before stopping launch-ledger children. Its admission fence covers Bash tools and workflow commands, including when they run in the same worker. Shell environment handling, capture attribution and completion, command events, timeout output, and runner safe-boundary cancellation policy are unchanged. Managed background-job APIs are separate and unchanged.

## Worker-death supervision

The intermediate dedicated-group change alone would regress abrupt worker-stop containment: the launch reaper and launcher Drop signal the original recorded worker group, and their marker lookup does not discover new Bash groups. The follow-up therefore adds a private mode of the same CLI executable, invoked before normal CLI initialization. The supervisor lives outside the worker's group and owns the real target `Child` in its own group. A worker-owned control pipe is the liveness lease; timeout/drop closes it, and worker SIGKILL closes it in the kernel. The supervisor kills its original target group and unreaped direct child, then reaps the child. Neither the worker nor any disk record supplies a PID to kill.

The supervisor forwards stdout/stderr concurrently using bounded copy buffers, without protocol text, and returns the target's exit code or signal. Its stdin is reserved for control; the command receives null stdin as before. Caller environment clearing, environment overrides, cwd and arguments are applied to the supervisor and inherited by the target. Capture attribution uses the supervisor as the root of the captured subtree. Target startup failure returns supervisor status 125 with a diagnostic on stderr; it is not reported as a successful command.

The normal CLI configures the exact current executable before dispatch. Embedded library callers without this configuration retain the process-local registry behavior; they do not gain worker-death supervision. On Unix the private supervisor uses a current-thread Tokio runtime and a nonblocking control reader. It refuses to spawn when control is already closed. The worker verifies that its control writer is close-on-exec, so subsequent commands cannot inherit it and suppress EOF. The target receives null stdin. After cancellation, reaping has a three-second bound; a kernel process that cannot reap after SIGKILL is reported as an error, not a confirmed stop.

## Limits

No persistent owned-runtime drain contract is established. Descendants deliberately escaping the assigned target group remain outside the cleanup guarantee. Killing the supervisor itself with SIGKILL defeats its cleanup; the worker never does that. The launch reaper remains separate and is not claimed to discover arbitrary groups. Explicit managed background-job APIs are unchanged.

## Separate anchored group observation

A direct-child exit status is not a whole-group terminal receipt. Before reaping, the guard now caches a separate `GroupObservation` while retaining the actual unreaped child. Ordinary command status remains available even when this stronger observation is unknown. A cached unknown result cannot become terminal merely because a later cleanup retry returns the child's cached exit status.

On macOS, the observer queries only the exact original PGID through libproc's `ByProgramGroup` filter. It requires a non-full enumeration buffer, no more than 256 members, valid matching identities and group IDs, and two identical snapshots containing only zombies (or an empty group). Sleeping and suspended processes remain nonterminal. Two snapshots address a child forked between enumeration and a parent's terminal-state observation. Zombies are considered nonexecuting; the receipt does not claim that init has reaped them. `members` is the count observed and may be zero; the ownership anchor is retained independently.

Darwin lists the retained zombie anchor but can return `ESRCH` for its BSDInfo. For that exact PID only, the observer uses the preceding owned-child `waitid(EXITED|WNOWAIT)` result as terminal identity evidence. Other members still require readable matching records, or observation remains unknown. This distinction was confirmed with a disposable unreaped shell: enumeration returned the anchor while repeated BSDInfo reads returned `ESRCH`; buffer capacity was not exhausted.

The observation has one 250 ms deadline shared across cancelled attempts and retries. Unsupported platforms, denied reads, incomplete enumeration, malformed records, unavailable state, deadline expiry, or loss of the anchor produce a typed unknown receipt. Linux deliberately reports unsupported rather than scanning all of `/proc`. Platform calls are synchronous but bounded in count and checked against the shared deadline between members. Dropping the future stops observation; cleanup retries retain the same budget and ownership anchor.

Durable managed-runtime publication must inspect this receipt through the observer adapter. Only a terminal receipt for the target's actual original PGID supports that group claim; unknown must leave its durable execution unresolved without changing the target's ordinary exit code.

## Validation

The moved registry retains its six real-process ownership regressions, including moved direct children and descendants outliving their group leader. Two additional tests call the actual Bash tool: timeout after shell exit and dropping an in-flight call after independently observing shell exit. Both require the background child to stop. Existing Bash capture, status, environment, descendant timeout and dropped-future tests remain in place.

Real-binary supervisor tests cover stdout/stderr and exit-code fidelity, cwd/environment, target SIGTERM and SIGPIPE status, streaming before target completion, control EOF after the shell exits, and actual owning-worker group SIGKILL followed by descendant and supervisor exit. Additional cases cover pre-spawn closed control, target spawn failure, and an unrelated concurrent command remaining alive. Tests read marker PIDs only for observation; signals use actual owned `Child` handles or the original dedicated group reserved by an unreaped handle.

Scoped formatting and whitespace checks were run. Cargo execution and the isolated controlled-provider replay are delegated to the central integration lane; this source handoff does not claim those checks passed.

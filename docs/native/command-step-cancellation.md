# Stop process-owned workflow command steps on signal exit

Baseline: `59fa574f5c8afbaa6ac1ececf67de0d98f31ff53`.

## Observed defect

A real isolated workflow running `/bin/sleep` returned `cancelled` from the CP cancellation endpoint and its workflow worker exited by SIGTERM. The command child remained alive, reparented to PID 1. The private acceptance receipt is `/private/tmp/rupu-c18-command-cancel-shipped/result.json`.

`run_step::execute` previously relied on Tokio `kill_on_drop`. The CLI's signal exit re-raises the signal without unwinding those futures; its child-stop thread handled only the separate agent/workflow launch ledger. Command steps were not enrolled there.

## Change

- Every command is spawned into its own process group and immediately enrolled in a process-local registry holding the actual unreaped `Child`, not a PID supplied by storage or a caller.
- The registry lives in `rupu-tools::command_process` and is shared with Bash tools, so signal-exit cleanup reaches both execution paths. See `bash-owned-command-cancellation.md` for the Bash regression and crash-containment limits.
- The spawn/admission lock prevents a command from slipping between the shutdown snapshot and fence. Once signal shutdown starts, new command admission fails.
- Concurrent stdout/stderr reads retain the unreaped group leader until inherited output pipes close. This protects group identity even if the leader exits while a descendant retains its pipes.
- The signal-exit thread sends TERM to owned groups, waits 250 ms, and sends KILL. Reaping is suspended during that grace period under the same per-child lock used to signal, so a recycled numeric PID is not used as authority. If a command changes its group, the directly owned child is still signalled.
- Dropping an execution future, a timeout, or an output-read error kills its owned group. Normal completion has reaped the child, and no longer signals it.
- Both the existing SIGTERM and SIGINT paths reach the hook. If creating the child-stop thread fails, direct command cleanup still runs synchronously before the signal is re-raised.

No new dependency, raw PID-file reader, server-wide action, or cross-process drain API is added. This does not establish durable app ownership, stop another process's commands, or promise to contain intentionally daemonized descendants that escape the assigned process group.

## Validation

Six additional real-process regressions cover:

1. A running sleep command stops and later command admission is refused.
2. A descendant retaining inherited output pipes stops after its shell leader exits.
3. Timeout stops that descendant without fencing subsequent unrelated commands.
4. Dropping/aborting the execution future stops its owned descendants.
5. Stopping one registry does not stop a command owned by another registry.
6. A direct child that moves to the test parent's existing group is stopped while its descendant remains in the original group. Cleanup signals the original group and the still-unreaped direct child separately; it never signals the child's new group.

The existing command argv, stdout/stderr, status, timeout and parsing tests remain intact. Scoped formatting and whitespace checks pass. The source tests and CLI binary build are pending the central Cargo slot; the parent runtime lane owns repeating the actual CP/workflow cancellation against the integrated binary. This file does not claim those pending checks passed.

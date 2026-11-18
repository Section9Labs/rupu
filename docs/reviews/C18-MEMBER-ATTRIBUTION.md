# Parallel and panel transcript attribution

The genuine controlled-message workflow exposed an HTTP 501 when opening its
parallel sender transcript. Its AgentStarted event named the exact child and
path, but the workflow had no attempts or checkpoints. The typed transcript
endpoint correctly refused this incomplete ownership evidence. AgentStarted
alone is insufficient: the remote placement producer emits the same event type
without a host field.

The parallel, panelist, and panel-fixer launch paths now append the existing
AttemptRecord before AgentStarted/provider launch. Parallel and panelist writes
occur after the concurrency permit, so queued work does not claim to have
started. Records retain the workflow, step, unit, sub-identity, child run, and
path. These specific paths dispatch locally; existing placed linear/fanout paths
continue recording their actual host. Ledger failure retains the existing
best-effort behavior, and typed access still refuses missing evidence.

No transcript access guard changed. No historical attempt was synthesized.
The old workflow remains unsupported; a fresh actual workflow is needed for
native acceptance. No native semantic error mapping was added because the API
returns prose without a stable unsupported-attribution code.

Regression coverage:

- Real MockProvider workflow asserts each parallel/panel attempt is already
  persisted when the factory receives its launch, then matches its actual
  transcript prologue and result identity.
- Existing multi-round panel/fixer integration now verifies one exact attempt
  for every emitted AgentStarted, with global live unit index and path.
- Typed observation-member proof uses the real RunStore attempt writer and
  accepts exact local attribution while refusing remote, wrong unit, wrong run,
  and wrong path. Existing no-attribution refusal remains unchanged.

Validation at commit: rustfmt on the four changed Rust files and git diff
--check passed. Cargo and native acceptance are parent-owned and pending.
Focused commands (run from the integrating backend checkout):

```sh
cargo test -p rupu-orchestrator --test it attempts_ledger -- --nocapture
cargo test -p rupu-orchestrator --test it usage_ledger_e2e::panel_and_fixer_units_are_ledgered_with_real_tokens -- --nocapture
cargo test -p rupu-cp workflow_observation::live_tests -- --nocapture
```

Panel result items retain their established round-local index semantics;
attempts use the actual global live event index. Opening old/later-round result
items remains subject to the existing exact-attribution checks. This patch does
not claim to repair that separate representation mismatch.

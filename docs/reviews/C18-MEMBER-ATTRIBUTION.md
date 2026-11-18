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
cargo test -p rupu-cp workflow_observation::tests::live -- --nocapture
```

Panel result items retain their established round-local index semantics;
attempts use the actual global live event index. Opening old/later-round result
items remains subject to the existing exact-attribution checks. This patch does
not claim to repair that separate representation mismatch.


## Configured collection aliases

The combined backend test run failed all four attempts-ledger tests with
NotADirectory before dispatch. The newly required explicit-unowned ownership
publication passed the original RunStore root into its strict no-follow walk;
macOS temporary paths commonly start at the /var alias. ExecutionLease already
resolves that configured collection alias, but publication did not.

Workflow publication now resolves only the trusted configured collection root
before joining the validated run ID. The run directory and sidecar remain under
the unchanged strict no-follow writer. Regression cases exercise an explicit
configured collection symlink, a completed real MockProvider workflow with its
unowned sidecar and attempt records, and refusal of linked child-run/lease paths
without changing an outside sentinel.

Diagnostic evidence: the existing frozen combined test executable passed the
exact parallel-and-panel producer test (1/1, 0.30 s) when TMPDIR pointed at the
canonical /private/tmp root. This isolated the alias failure without rebuilding
or modifying the shared target. The source fix/new regressions have rustfmt and
diff checks only; parent owns the rebuild under the normal macOS temporary path.

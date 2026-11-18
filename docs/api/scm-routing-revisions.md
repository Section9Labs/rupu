# Revision-bound SCM routing edits

The optional `scm.rules_revision.v1` host feature adds local-only review/edit/reorder/delete support for the ordered global SCM routing rules. It does not test repository access or obtain credentials.

`GET /api/scm/rules/snapshot?host=local` returns:

```json
{"schema":"rupu.scm.rules.v1","revision":"sha256:<64 lowercase hexadecimal digits>","rules":[{"owner":"acme/*","account":"github"}]}
```

`PUT /api/scm/rules/snapshot?host=local` accepts:

```json
{"expected_revision":"sha256:<revision from GET>","rules":[{"path":"/work/*","account":"gitlab"},{"owner":"acme/*","account":"github"}]}
```

The existing resolver checks explicit account selection first, then matching owner rules, then matching path rules, preserving order within each tier. Moving a path rule above an owner rule does not make it override an applicable owner rule. Patterns retain existing semantics: exact text, `*`, or a trailing `/*`; other wildcard syntax is literal.

The result has the same schema and the exact committed order. An empty rules array removes all rules; it does not remove account configuration. The existing `GET /api/scm/rules` array and `POST /api/scm/rules` append contracts remain unchanged.

The current `cp serve` SCM adapter rereads configuration for each new request and pins one immutable adapter for that request. Saved rules affect subsequent SCM requests; this receipt does not claim that already-running agent contexts have been replaced or that any repository is authorized.

The revision binds the exact global config path, its presence and all bytes of the config. An account change, unrelated config edit, or legacy append invalidates a reviewed revision. It is opaque to clients. Responses contain routing values only, never config text or credentials.

The request, current config and resulting config are each limited to 1 MiB. The editor supports at most 256 rules. Each rule requires exactly one nonempty owner or path selector (at most 4,096 UTF-8 bytes), and an exact configured GitHub/GitLab account name or bare `github`/`gitlab` identity (at most 256 UTF-8 bytes). Control characters are refused. Account names are not Unicode-normalized or case-folded. Known account identity is not proof of credential or network readiness. Unknown input and query fields are rejected. A legacy unknown-account rule must be corrected or removed in the replacement; legacy append retains its existing warning behavior.

## Transaction and recovery

Comparison, validation and atomic replacement share the existing config sidecar lock with CLI/API rule append and other cooperating config writers. Replacement attempts the lock without waiting and refuses a symlink or nonregular lock file on Unix; it never truncates the sidecar before locking. Unrelated TOML content and account tables are preserved with `toml_edit`; the rules section itself is rewritten, including its internal comments. The usual backup is retained. The receipt is derived from committed bytes under the lock, not from a later unlocked read.

A second bounded read detects observed external edits before replacement. This is not a hostile-filesystem or arbitrary-editor transaction guarantee: writers that do not respect the advisory lock can still race after that recheck. Reads refuse symlink/nonregular config files on Unix and do not create a lock or config file. The existing shared config backup/write helper remains the persistence mechanism.

- `409`: stale revision or busy config. Reload and review again; do not automatically repeat the mutation.
- `400`: invalid revision, rule, config or unsupported query shape.
- `413`: request body over the limit.
- `422`: JSON schema mismatch, including unknown JSON fields.
- `501`: remote host or read-only deployment.
- `500` or lost connection: outcome may be unconfirmed. Read current state and reconcile before any deliberate resubmission.

An unchanged reread is not proof that an earlier request was rejected; clients must retain their uncertain-send review. Authentication follows the surrounding control-plane API policy. No remote routing, forge mutation, credential update or live repository acceptance is supplied by this endpoint.

## Focused validation

On the isolated `59fa574` backend baseline, `cargo test -p rupu-cp --no-default-features --lib api::scm::rules --offline -j 2` passes 15 tests. Coverage includes ordered edit/reorder/delete, exact committed receipts, full-config revision conflicts, concurrent replacement and legacy append, busy lock refusal, Unix config/lock symlink refusal, Unicode account identities, malformed/oversized requests, unknown accounts, remote/read-only gates and unchanged legacy array reads.

`cargo test -p rupu-cp --no-default-features --lib config_write::tests --offline -j 2` passes all 23 existing config-write tests, including concurrent appends. These are disposable local fixtures; they do not test credentials, live forge access or installed service behavior. The integration route inventory is updated to exclude these reviewed operator-only writes from MCP exposure, and must be run again after combining backend changes.

The source-only build reports the existing missing `web/dist` placeholder and macOS large unwind-table linker warnings. This validation is not a packaged control-plane UI or release check.

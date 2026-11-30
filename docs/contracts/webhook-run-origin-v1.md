# Receiver-authored workflow webhook origin v1

The authenticated receiver records why a matched workflow was launched, independently of the event JSON supplied by a webhook sender. The existing event payload, event matching, run IDs, dispatch count and HTTP response stay compatible. No new HTTP write route or model tool is added.

## Authentication and matching

Only the HTTP handler, after its existing authentication check, can create a `VerifiedDelivery`. GitHub, Linear and Jira use the existing HMAC-SHA256 checks; GitLab uses its existing shared-token check. This proves acceptance by the configured local receiver, not provider account identity. Event classifications may depend on unsigned transport event headers as well as body fields. Existing freshness rules remain unchanged: Linear enforces its timestamp window; the other handlers do not add freshness checks here. Existing replay behavior is unchanged: a replay may dispatch another run. The capability passed to the production dispatcher has private fields and no `Deserialize` implementation; public `dispatch_event`, manual launch, poll and submitted event JSON cannot create it.

Each accepted, mapped delivery gets a receiver-generated `webhook_<ULID>` receipt. The matching loop records its canonical event, selected alias, exact configured trigger pattern and whether a filter was evaluated successfully. These values come from the mapper and matching engine, never from `event.id`, `event.webhook_origin` or vendor-provided origin objects. Before execution, the launcher reparses the selected workflow and rejects a changed parsed definition (including steps and trigger rules). The loader supplies parsed definitions, so formatting-only reloads remain equivalent; the fingerprint below binds the executed bytes. It binds the evidence to the actual generated run ID, actual registered workspace ID and the SHA-256 of the YAML that will be snapshotted.

The optional `delivery_id` is a bounded printable ASCII identifier taken only from the relevant transport header (`X-GitHub-Delivery`, `X-GitLab-Event-UUID`, `Linear-Delivery`, or `X-Atlassian-Webhook-Identifier`). It is **observed correlation data**, not authenticated header identity: a body HMAC does not bind that header. No payload fallback is used. Missing, empty, control-containing or >256-byte IDs are omitted. Secrets, signature values, authorization headers, other headers and copies of request bodies are not retained in this evidence. The existing run event payload remains unchanged.

## Durable ownership

`<run directory>/webhook_origin.json` is created once, with `create_new`, before workflow execution. The file, its run directory and the parent directory entry are synced before launch proceeds. Any persistence failure aborts that launch. It is not overwritten on resume, and the whole run directory carries it into archive. A failure before `run.json` exists can leave prepared evidence in an otherwise unstarted run directory; that is not published as a launched run by the CP.

This uses the same local filesystem trust boundary as run records. It is not tamper-proof against a user who can rewrite the run store. There is no new request field that permits clients to submit this sidecar. Manual, polling and legacy runs have no evidence. There is no global delivery inbox: unmatched and unauthenticated requests do not create workflow run records.

## Bounded CP projection

Capability: `workflow.webhook_origin.v1`.

Existing workflow observation capture and latest/frontier responses include these fields under `run`. Existing project workflow-history responses include the same fields on the already-scoped, selected page rows:

- `webhook_origin_state`: `available`, `missing`, or `unavailable`.
- `webhook_origin`: present only for `available`.
- `webhook_origin_reason`: `webhook_origin_unverified` only for `unavailable`.

Reserved fields in raw `run.json` are stripped before projection. Only a typed sidecar with exact run, workspace and workflow identity, a matching snapshot fingerprint and matching event trigger/pattern/filter presence can become `available`. Missing evidence is not reconstructed from the run event or current workflow configuration. Malformed, mismatched, oversized or unsafe optional evidence is unavailable without suppressing the primary run. Existing request-wide work/deadline budgets remain enforced. The full capture’s existing mandatory workflow-source limits are unchanged; a frontier-only optional source proof failure is unavailable.

```json
{
  "schema_version": 1,
  "source": "authenticated_webhook_receiver",
  "receipt_id": "webhook_01J00000000000000000000000",
  "received_at": "2026-11-30T12:00:00Z",
  "vendor": "github",
  "authentication": "hmac_sha256",
  "delivery_id": "observed-transport-id",
  "canonical_event_id": "github.issue.labeled",
  "matched_event_id": "issue.queue_entered",
  "trigger_pattern": "issue.queue_entered",
  "filter_evaluated": true,
  "run_id": "run_example",
  "workspace_id": "ws_example",
  "workflow_name": "triage",
  "workflow_fingerprint": "sha256:<64 lowercase hexadecimal digits>"
}
```

`vendor` is `github|gitlab|linear|jira`; `authentication` is `hmac_sha256|shared_token` (shared token only for GitLab). Delivery ID is nullable. The filter expression is not duplicated: consumers may display it from the exact matching captured workflow snapshot, never current configuration. A glob pattern or semantic alias is preserved verbatim, not re-evaluated by the consumer.

Sidecar limit: 16 KiB. Snapshot source limit: 1 MiB. Observation reads participate in the existing anchored reader, capture budgets and source fingerprint. History reads only the selected <=100 rows after project/local ownership and pagination; proof reads have an aggregate 8 MiB budget per page. A failed optional history proof is unavailable, never an empty or fabricated receipt.

History `q` semantics do not change. The receiver's returned run ID can use existing run-ID search. **Delivery substring search is deferred**: adding sidecar/source reads to the existing full catalog scan would materially increase history work. A displayed history page is not a global delivery search result.

## Validation scope

Focused Rust fixtures cover signed matching and semantic aliases, invalid signatures, nonmatching filters, event JSON spoof attempts, ordinary dispatch absence, changed rules, header bounds, durable ownership/snapshot checks, no overwrite, persistence errors, CP capture/latest/history and archive/malformed evidence. Candidate loopback acceptance and test results are recorded separately; fixture declarations alone are not execution evidence.

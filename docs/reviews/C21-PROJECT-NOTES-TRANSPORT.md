# C21 project-note transport

Baseline: `103d55571212c301e7ed36ee25101cf0a84c7cc1`. This contribution depends on the separately integrated `rupu-project-notes` domain crate. Source and test cases are authored; compilation and execution are owned by the parent integration lane and are not claimed here.

## Contract

The connected instance resolves `ws_id` from its own workspace registry before constructing the domain store. Only omitted `host` or `host=local` is accepted. Every result is rechecked against the registered project ID and path before publication; a changed owner makes a potentially completed write uncertain rather than reporting success against the new binding. No operation starts a provider, session or workflow.

- `GET /api/projects/:ws_id/note-import-preview`: exact `path` under `.rupu/memory`; returns unchanged UTF-8 content, byte count, SHA-256, relative path, project ID and project binding without creating notes.
- `GET /api/projects/:ws_id/notes`: `offset=0`, `limit=25` (maximum 50), `include_archived=false`, optional `query`; returns `NotePage` from the domain.
- `POST /api/projects/:ws_id/notes`: `{note_id,title,content}`; stable caller-retained creation identity, original receipt on matching replay.
- `GET /api/projects/:ws_id/notes/:note_id`: optional `revision`; current head or an explicit retained revision. Optional `expected_project_binding` rejects a rebound owner during import-recovery reads.
- `PUT /api/projects/:ws_id/notes/:note_id`: `{expected_revision,title,content}`; checked edit, retained history. Unchanged content/title returns the same head revision.
- `GET /api/projects/:ws_id/notes/:note_id/history`: bounded `offset`/`limit`, newest-first revision summaries.
- `POST /api/projects/:ws_id/notes/:note_id/archive`: `{expected_revision,archived}`; `false` restores. Same state returns the same revision.
- `POST /api/projects/:ws_id/notes/:note_id/import`: `{title,relative_path,expected_sha256,expected_project_binding}`; imports only explicitly reviewed bytes under `.rupu/memory`, retaining original source provenance. The path does not shadow a note whose ID is `import`.

`GET /api/host/info` advertises `project.notes.v1` for the domain read surface and `project.notes.write.v1` only in a mutation-capable deployment (the existing launcher-present convention). `project.notes.import_preview.v1` additionally advertises exact bounded import preview. These flags do not promise model retrieval or frozen turn inclusion; those capabilities are separate.

Errors retain the existing human-readable `error` field and add `code`; revision conflicts also carry `current_revision`. Codes: `invalid_input`, `not_found`, `revision_conflict`, `already_exists`, `owner_changed`, `limit_exceeded`, `corrupt_store`, `store_unavailable`, `unsupported_host`, `read_only`, `invalid_query`, `invalid_body`, `busy`, `archived`, `source_changed`. Domain I/O details are not exposed as filesystem paths. Requests never retry automatically.

Operator MCP exposes `projects.notes.{list,get,history,create,preview_import,import,update,archive}` over these same HTTP handler schemas. The CLI provides `rupu project-notes --project <exact-ws-id> {list,show,history,create,preview-import,import,update,archive,restore}` against the same store; it neither discovers/registers a project implicitly nor implements separate note persistence. CLI format validation precedes mutation. All content reads and writes remain bounded by the domain.

## Verification scope

Nine CP tests cover version/history/archive round trip, original creation readback, typed stale conflicts, local/read-only capabilities, bad bounds/unknown fields/cross-project reads, explicit source-digest import, MCP route/schema coverage, and a registration replacement during a store action. Additional import cases prove CRLF/final-newline bytes survive preview without creating notes and a first-import/recovery cannot follow a reassigned project even with the same content and ID. One CLI test proves its write is visible to the same domain store, rejects another project and refuses an unsupported output format. Fixtures use private temporary projects; there are no provider or service calls.

Recommended centralized commands after merging the domain crate:

```
cargo test -p rupu-cp --lib api::project_notes::tests::
cargo test -p rupu-cli --lib cmd::project_notes::tests::
```

Native UI, live cross-session model use, remote instances, package installation and production release remain separate acceptance items.

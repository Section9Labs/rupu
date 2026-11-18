# Coverage observations

New additive feature: `coverage.observation.v1` on the owning control plane.

`GET /api/coverage/:target/observation` requires a registered `ws_id`, defaults to local host, accepts `section=overview|assertions|files|findings|concerns|audit|runs|gaps|agreement`, `limit` 1–100 (default40), literal `q` up to256bytes, and either a signed `cursor` or an optional existing `snapshot`.

The envelope contains `kind:coverage_observation`, `version:1`, `owner_host_id`, `ws_id`, `target_id`, `section`, exact `query`, opaque `snapshot`, `offset`, `rows`, `next_cursor`, `matching_rows`, and `evidence`. Cursors bind the coordinator root, registered workspace/path, target, capture, section, query, page size and offset. Snapshot reuse binds owner and exact query. A source append, replacement, rewrite, missing/created source or expired capture requires restart (409), never cross-snapshot paging.

Source reads run in bounded blocking work. A semaphore permit lives inside the blocking closure, including after HTTP cancellation. File-touch input is folded while scanning; duplicate read ranges do not multiply output. Internal file contribution representatives preserve paths and per-run attribution/times for the existing reducer, and are never serialized as invented tool events. Other typed source rows are bounded. Audit and run reducer functions accept captured inputs without performing another unbounded disk read; existing legacy routes retain their prior behavior.

Hard limits:128MiB file-ledger scan and32MiB independently per other JSONL source (228MiB total with catalog),1million file rows,100k other rows per source,64KiB source/projected row,4MiB catalog,2k catalog concerns,20k distinct files,5k runs in file capture,100k file/run memberships,128 attributions and1024 distinct ranges per file,10million estimated join operations,20k rows per projected section,4MiB per-section projections (at most36MiB total),64MiB cache/eight observations/ten-minute TTL,768KiB page payload. Limits and malformed/torn input set `source_complete:false` and stable reasons. They do not become complete when the final cursor ends. `matching_rows` counts only matching captured projection rows. Numeric overview values count captured inputs, not the entire uncaptured target.

Queries create a new capture. File folding selects matching paths during the full bounded scan, so a specific late path remains discoverable beyond an earlier unfiltered projection limit. Such captures carry `query_scoped` and never claim complete target coverage. Other sections apply literal value matching within their captured projection. A query change cannot reuse a snapshot.

This API intentionally favors an honest bounded partial observation over downloading a massive JSON payload. It does not yet provide an unlimited indexed audit of arbitrarily many concern/file Cartesian pairs. Unsupported or partial audit sections must remain visibly qualified by the client.

Validation and exact source provenance will be added after focused tests and the copied genuine-ledger read. No server, original ledger, provider or execution is mutated by that read; native/HTTP acceptance is separate.

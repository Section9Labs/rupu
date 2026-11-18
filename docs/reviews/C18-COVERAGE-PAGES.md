# Coverage observations

New additive feature: `coverage.observation.v1` on the owning control plane.

`GET /api/coverage/:target/observation` requires a registered `ws_id`, defaults to local host, accepts `section=overview|assertions|files|findings|concerns|audit|runs|gaps|agreement`, `limit` 1–100 (default 40), literal `q` up to 256 bytes, and either a signed `cursor` or an optional existing `snapshot`.

The envelope contains `kind:coverage_observation`, `version:1`, `owner_host_id`, `ws_id`, `target_id`, `section`, exact `query`, opaque `snapshot`, `offset`, `rows`, `next_cursor`, `matching_rows`, and `evidence`. Cursors bind the coordinator root, registered workspace/path, target, capture, section, query, page size and offset. Snapshot reuse binds owner and exact query. A source append, replacement, rewrite, missing/created source or expired capture requires restart (409), never cross-snapshot paging.

Source reads run in bounded blocking work. A semaphore permit lives inside the blocking closure, including after HTTP cancellation. File-touch input is folded while scanning; duplicate read ranges do not multiply output. Internal file contribution representatives preserve paths and per-run attribution/times for the existing reducer, and are never serialized as invented tool events. Other typed source rows are bounded. Audit and run reducer functions accept captured inputs without performing another unbounded disk read; existing legacy routes retain their prior behavior. Model agreement reads the bounded assertion capture independently, so an expensive file/concern audit does not suppress agreement rows.

The independent bounds are:

| Stage | Bound |
| --- | --- |
| File ledger | 128 MiB / 1 million rows |
| Each other JSONL source | 32 MiB / 100,000 rows |
| Catalog | 4 MiB / 2,000 concerns |
| Source or projected row | 64 KiB |
| File fold | 20,000 distinct files; 5,000 runs; 100,000 file/run memberships |
| Each file | 128 attributions / 1,024 distinct read ranges |
| Audit join | 10 million estimated operations / 32 MiB estimated duplicated output |
| Each projected section | 20,000 rows / 4 MiB |
| Serialized projection cache | 64 MiB / eight captures / ten-minute TTL |
| Page payload | 768 KiB, plus its small envelope |
| Concurrent captures | Two blocking readers per process |

The maximum source scan is 228 MiB across the five files; it never allocates the full file ledger. Projection budgets are independent so a large assertion section cannot starve findings or runs. Limits, malformed rows and torn input set `source_complete:false` and stable reasons. They do not become complete when the final cursor ends. `matching_rows` counts only matching captured projection rows. Numeric overview values count captured inputs, not the entire uncaptured target.

Queries create a new capture. File folding selects matching paths or attribution values during the full bounded scan, so a specific late path or file-only run remains discoverable beyond an earlier unfiltered projection limit. A concern query retains the bounded file population and narrows audit catalog/assertions to matching concerns before estimating work. Such captures carry `query_scoped` and never claim complete target coverage. Other sections apply literal value matching within their captured projection. A query change cannot reuse a snapshot. Overview always returns the capture metadata even with a query.

A legacy concern audit row may contain more than 64 KiB of path arrays. That row is omitted with `oversized_projection_row`; its individual gaps can still be paged through the `gaps` section using the catalog concern ID. This does not turn an omitted concern into a zero-result assessment. Clients must retain the explicit partial explanation.


This API intentionally favors an honest bounded partial observation over downloading a massive JSON payload. It does not yet provide an unlimited indexed audit of arbitrarily many concern/file Cartesian pairs. Unsupported or partial audit sections must remain visibly qualified by the client.

Validation on source commit `53f61bd`:

- `cargo test -p rupu-cp --no-default-features --lib api::coverage --offline -j2`: 26 passed, one explicitly ignored recorded-data test. Coverage includes route owner/bounds, cursor tampering and binding, changed-source invalidation, independent section budgets, malformed/torn/oversized input, late-path search, concern-query gaps, file-only run attribution, and model agreement surviving an audit allocation limit.
- `cargo test -p rupu-coverage --lib --offline -j2`: all 320 passed. Existing disk-backed audit and run behavior retains its regression coverage.
- The ignored `copied_recorded_target_has_bounded_pages` test was run separately through the exact compiled CP test binary against a byte-verified private copy of a genuine recorded target: passed. The source file ledger is 112,551,182 bytes. Copy manifests and measured responses remain outside Git in `/private/tmp/rupu-c18-coverage-recorded` and `/private/tmp/rupu-c18-coverage-inputs.json`.

Final debug-build measurements from that copied target (an acceptance sample, not a controlled performance comparison):

| Observation | Result |
| --- | --- |
| Initial bounded capture | 1,154 ms |
| Cached first pages across nine sections | 0–6 ms, largest 78,484 bytes |
| File first seen at distinct-path position 100,001 | Found by query in 4,626 ms; 114,967,800 source bytes examined across ledgers/catalog |
| Concern-ID gap query | 40 of 20,000 captured matching gaps in 1,368 ms |
| Independent model agreement | 135 captured rows; first 40 in 1 ms |

The initial capture retains 20,000 file views, 1,882 folded assertions, 320 findings, 441 catalog concerns and 169 runs. The serialized file section retains 11,446 rows under its separate 4 MiB bound. These are captured counts. The unfiltered global audit and gaps exceed the join-work limit and remain explicitly unavailable in that capture. Concern-specific gaps remain available; oversized legacy concern rows remain omitted with a reason.

The copied source contains syntactically invalid JSON lines (17,233 file-ledger lines and two finding lines), and a torn tail. Those defects remain explicit partial evidence. All four copied source files retained their original SHA-256 after reading. No original ledger, server, provider or execution was mutated. The successful route test is an in-process router test; a deployed HTTP service, native screenshots, runtime pin and release acceptance are separate integration work.

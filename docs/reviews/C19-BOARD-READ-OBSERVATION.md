# Nonmutating session compaction observation

Baseline: `9a57cf649b13b1bc2c7c138121a56bb49be65b33`.

Session GET previously took the compaction write lock and could delete stale markers while reading. The read-only recorded-history acceptance fixture refused the write-open and returned HTTP 500, even with no compaction marker. This is a real observation/mutation boundary defect; it is not evidence that ordinarily writable production sessions fail.

Session GET now uses a bounded, nonmutating marker observation. It never creates or opens `session.lock`, deletes a marker, or writes session history. The marker must be a regular file, at most 64 KiB; Unix opens refuse symlink following and blocking special files. File identity/size/change timestamps must match before open and after process observation. Replacement, malformed, oversized and unreadable records remain unavailable.

The additive `compaction_observation` object contains `status` (`missing`, `live`, `stale`, `unavailable`) and an optional bounded reason. Existing `compacting` is true/false for known observations and null for unavailable state; `compaction` contains only the observed live marker. This is presentation metadata, not mutation authorization. All command admission continues through existing locked `live` checks and cleanup.

Focused runtime tests cover no-lock reads, live/stale byte preservation with exact process birth forwarding, malformed/nonregular/oversized files, atomic replacement, and symlink refusal. The actual router test reads missing/malformed/stale sessions with an intentionally unusable lock, verifies HTTP 200 and original bytes, and confirms mutation-side checks still refuse the unusable lock.

The explicit ignored fleet test `natural_operator_expiry_and_concurrent_reassignment_preserve_exact_tokens` uses actual Board storage and the real 30-second TTL, without clock or record edits. It checks denial while held, natural expiry, four concurrent reassignment attempts with one winner, stale-token refusal and exact-token release. It is separate from native/HTTP/provider acceptance.

Formatting and diff checks are local. Cargo and genuine native/HTTP checks remain with the coordinated integration lane; source tests alone do not qualify those journeys.

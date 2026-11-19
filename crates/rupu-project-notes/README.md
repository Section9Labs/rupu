# Project notes domain

`rupu-project-notes` is a synchronous, low-dependency domain shared by operator
HTTP/MCP/CLI adapters and the runtime. It never starts a turn, enumerates another
instance, discovers projects, or imports checkout files automatically. Callers
resolve the exact registered project ID and canonical path first and run disk
operations off the async/UI executor.

The instance's `project-notes/<project_id>/notes.json` holds all note histories
and current heads in one versioned manifest. Writes acquire a nonblocking
cross-process lock, validate current state and owner bindings, fsync a private
temporary file, rename it atomically, and sync the directory. Immutable revisions
and heads cannot commit separately. Root, child directory and lock identities are
rechecked before/after publication. Storage corruption is not interpreted as an
empty catalog and is never repaired by overwriting existing data.

`create` uses the operator's durable note ID. An identical original request returns
its original revision even after later edits or archive; a different payload with
the same ID conflicts. Update/archive/restore require an expected revision;
immediate identical replay returns the already accepted result. Readback remains
the appropriate recovery after ambiguous transport failure. Busy writers return
an explicit error and do not retry automatically.

`read` may retrieve an immutable historical revision. `read_current` and `freeze`
require the exact current revision and refuse archived notes. `freeze` reads one
manifest snapshot, rejects duplicate/foreign selections and returns owned content,
revision, content hash and source provenance. `FrozenNotes::validate` verifies its
internal limits/integrity; the caller must separately check endpoint, host, session
and project ownership at dispatch. Saved or frozen content is not proof of model
use and is never privileged instructions by itself.

Read-only `preview_import` returns the exact UTF-8 bytes (including CRLF and
final-newline state), SHA-256 and registered project binding. Explicit import
accepts only that reviewed file beneath the registered project's `.rupu/memory`,
with both the expected SHA-256 and expected project binding. A first import
cannot adopt a newly rebound project simply because no notes manifest exists yet. Descriptor-relative no-follow
reads reject symlinks, hard links and nonregular files, then revalidate the file
and every traversed directory against the retained descriptors before returning. The source file is never
modified. Imported path/hash remains original provenance after editing; it must
not be confused with the current content's hash.

## Bounds

- IDs: 1–80 ASCII letters, digits, `_` or `-`.
- Titles: 1–200 UTF-8 bytes, no surrounding whitespace or control characters.
- Content: at most 64 KiB per revision, UTF-8 with no NUL.
- Project: at most 256 notes including archives, 128 revisions per note and
  8 MiB aggregate retained content. Archive admission reserves a revision and
  content bytes for Restore; other edits cannot consume that reservation.
- Catalog/history pages: 1–50 rows, explicit `next_offset`; query text ≤256 bytes.
- Frozen turn input: at most 16 distinct notes and 128 KiB aggregate content.
- Serialized manifest: at most 64 MiB including JSON escaping/metadata.

No history is silently removed at a limit. Archive is reversible while remaining
within these reserved bounds. Permanent purge and cross-instance synchronization
are not implemented. The store does not associate notes with customers; customer
reassignment cannot transfer ownership.

Focused validation: `cargo test -p rupu-project-notes --offline`.
These are disposable filesystem/domain tests, not native UI or real model-use
acceptance. No remote transport, capability advertisement, HTTP contract, CLI
parsing or transcript renderer is implemented by this crate.

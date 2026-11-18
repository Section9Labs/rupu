# Exact Automation and project Agentiflow contracts

Backend baseline: 59fa574f5c8afbaa6ac1ececf67de0d98f31ff53, refreshed from origin/main before implementation. This is an additive native-operator contract; legacy unscoped reads/runs retain their existing behavior.

## Automation

Capability: `autoflow.scoped_operations.v1`. It describes route availability, not authorization or a runnable launcher. Exact requests use the catalog's **slug** in the route and `scope_kind=global|project`, with `scope_id` required only for a registered project. YAML `name` is a separate human/engine identity and may differ from the slug.

- `GET /api/autoflows/:slug?...` returns the existing `autoflow_show` / version 1 / `item` shape, plus top-level `slug`, `name`, `scope_kind`, `scope_id`, `revision`, and `source_path`. Revision is lowercase SHA-256 hex of exact UTF-8 source bytes. Disabled definitions remain readable. There is no fallback to another layer or same-named file.
- `PUT /api/autoflows/:slug?...` accepts `{raw,expected_revision}`. It takes the shared cross-process workflow-definition lock through a no-follow regular-file descriptor, checks owner and revision again, preserves the YAML name and autoflow block, and returns the same source shape at the new revision. This permits editing when YAML name differs from slug. A changed revision is 409. Raw source is limited to 1 MiB. Saving uses an exclusive, unpredictable temporary file and descriptor-relative publication; a pre-existing `<stem>.tmp` symlink is never opened.
- `GET /api/autoflows/:slug/preview?...&issue_ref=...&expected_revision=...&mode=readonly|bypass&repo=...` is read-only. It validates exact source, enabled state, repository and issue source, effective mode, and current claim availability. Response: `{kind:"autoflow_scoped_preview",version:1,slug,name,scope_kind,scope_id,revision,source_path,issue,repo,permission_mode,ready:true,run_supported:<bool>}`. `ready` describes preflight, not execution; `run_supported` identifies whether a writable launcher and the installed AdminOps adapter can carry an exact source pin. No forge fetch or provider call is made.
- `POST /api/autoflows/:slug/run?...` accepts `{issue,repo,mode,expected_revision}`. It repeats preflight, refuses unsupported adapters, and hands the selected source/path/revision and working directory to the CLI through typed argv. The child checks the pin before its first issue fetch. HTTP 202 only means the process was started. The receipt carries the selected source identity and revision; it does not promise completed work.

Project runs bind the selected project's configured/checkout repository. Global runs require a chosen or configured tracked repository. The CLI executes parsed, verified source bytes rather than resolving the human name against a different directory. Unrelated malformed definition files do not participate in the selected-source resolution. Read-side file opens reject non-regular files, no-follow the final component, and cap bytes even during concurrent growth.

## Project Agentiflow creation

Capability: `agentiflow.project_create.v1` on Unix hosts. `POST /api/agentiflow-defs?scope_kind=project&scope_id=<registered workspace id>` retains the `{raw}` body and existing definition response. Omitted/global scope retains legacy creation rules. Explicit project creation may shadow a global name but never overwrites its own layer. The implementation traverses directories through no-follow descriptors and publishes a complete file atomically without clobbering an existing/concurrent target. Unknown projects, inconsistent selectors, escaping aliases/symlinks and collisions are refused. No provider work or launch occurs.

## Verification scope

Scoped unit/router regressions cover exact selected reads, distinct slug/name, disabled-source reading, no layer fallback, revision refusal, escaping source paths, read-only preview, one pinned launch request, source edits, project creation and no-clobber behavior. CLI argv checks cover source-pin propagation. These tests do not fetch a real issue, execute a provider turn, prove real cycle completion, or qualify native UI rendering. Parent integration owns native build and current-binary capture acceptance.

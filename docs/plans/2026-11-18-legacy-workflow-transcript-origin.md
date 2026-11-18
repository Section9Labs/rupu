# Legacy workflow transcript origin

Capability: `workflow.observation.legacy_transcript.v1`.

The existing `GET /api/runs/:workflow/observation/transcript` initial selector accepts one additional optional field, `expected_child_run_id`. This field is accepted only for an exact retained `events` row of type `unit_started` or `step_working`. It cannot be combined with a continuation cursor, a parent/result selector, or a step filter. Existing modern member selectors keep their prior behavior.

The caller's child ID is an assertion. The path is read only from the selected captured row. The row must name the selected workflow and a step, and the server checks all retained events, attempts, checkpoints, results and aggregate items for contradictory step/path/child/unit/branch or remote attribution. Missing logs are allowed; incomplete or malformed logs are not promoted to legacy authority. These checks use only the existing finite capture and its limits/deadline, with no history/catalog discovery.

Existing owner, registered-root confinement, anchored regular-file and bounded first-record checks then verify the asserted child's run/workspace. The authenticated window and continuation cursor contract is unchanged. It proves a recorded readable conversation, not completion, live execution, permission to launch, or child control.

The native finding review supplies this selector only from its retained canonical workflow context and independently verifies target run membership. A generic Coverage link without a parent remains unavailable. This patch creates no standalone metadata and does not rewrite historical paths.

## Qualification

Source-only, pending central compile and executable tests. `legacy_transcript_tests` exercises producer-shaped fixture records, not genuine workflow execution. Coverage includes valid legacy forms, no sidecar, wrong child/workspace/root/position, expired capture, retry isolation, conflicting units/results/items, remote attribution, malformed/partial evidence, path confinement, changed owner/prologue and symlinks. The public-route fixture exercises initial window and cursor exclusivity.

No runtime service or provider request was made for this patch. Byte-preserved relocated history cannot establish a relocated path's authority; qualify that history against its actual owning service or use separately recorded genuine local work. Do not label the fixtures or copied history as actual old-history transcript acceptance.

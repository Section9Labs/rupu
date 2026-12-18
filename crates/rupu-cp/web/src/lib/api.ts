/**
 * rupu Control Plane — typed API client + SSE helpers.
 *
 * Pattern lifted from the Okesu sibling project:
 *   • `ApiError` class with status + body
 *   • `request<T>` typed-fetch wrapper (same-origin, JSON)
 *   • EventSource-based subscribe helpers (unnamed `data` events → `onmessage`)
 */

import type { TranscriptEvent, TranscriptResponse } from './transcript';
export type { TranscriptEvent, TranscriptResponse } from './transcript';
import type { UsageSummary, UsageOverview, UsageTimelineBucket, UnpricedGap, UsageRunRow } from './usage';
export type {
  UsageSummary,
  UsageBreakdownRow,
  UsageOverview,
  UsageTimelineBucket,
  UnpricedGap,
  UsageRunRow,
} from './usage';
import type { FindingReport, ReportSummary, ClaimState } from './findingReport';

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

export class ApiError extends Error {
  status: number;
  body: string;
  constructor(status: number, message: string, body = '') {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.body = body;
  }
}

/** A human-readable message for anything a fetch chain can throw. The CP
 *  answers errors as `{"error": "…"}` — or, for an artifact it could not pull
 *  from its host, `{"unavailable": "<reason>"}` — so an `ApiError` yields that
 *  message (`error` preferred when both are present) rather than the raw JSON
 *  body; a non-JSON body is shown as text, and an empty one falls back to the
 *  HTTP status. A plain `Error` yields its message and anything else its
 *  string form. */
export function apiErrorMessage(e: unknown): string {
  if (e instanceof ApiError) {
    const raw = e.body.trim();
    try {
      const parsed: unknown = JSON.parse(raw);
      if (parsed && typeof parsed === 'object') {
        for (const key of ['error', 'unavailable'] as const) {
          const v = (parsed as Record<string, unknown>)[key];
          if (typeof v === 'string' && v.trim()) return v;
        }
      }
    } catch {
      // not JSON; fall through to the raw text
    }
    return raw || e.message.trim() || `Request failed (HTTP ${e.status})`;
  }
  if (e instanceof Error) return e.message;
  return String(e);
}

export type Failure = { kind: 'offline' | 'unavailable' | 'gone'; reason: string };

/**
 * The single-host paths answer 501 when a host cannot serve the request
 * (e.g. an old remote rupu, a transport with no such surface), 404 when the
 * host is no longer registered, and 502 when it gave no usable answer (spec
 * §7.1). Anything else, including a network error, is treated as offline.
 */
export function classifyFailure(e: unknown): Failure {
  const reason = apiErrorMessage(e);
  if (e instanceof ApiError) {
    if (e.status === 501) return { kind: 'unavailable', reason };
    if (e.status === 404) return { kind: 'gone', reason };
  }
  return { kind: 'offline', reason };
}

// ---------------------------------------------------------------------------
// Core fetch wrapper
// ---------------------------------------------------------------------------

/** The typed-fetch core: the parsed JSON body plus the response headers
 *  (absent on a test double that gives none). */
async function fetchJson<T>(path: string, init?: RequestInit): Promise<{ body: T; headers: Headers | undefined }> {
  const res = await fetch(path, {
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    ...init,
  });
  if (!res.ok) {
    const text = await res.text().catch(() => res.statusText);
    throw new ApiError(res.status, text || res.statusText, text);
  }
  if (res.status === 204) return { body: undefined as T, headers: res.headers };
  const text = await res.text();
  return { body: text ? (JSON.parse(text) as T) : (undefined as T), headers: res.headers };
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  return (await fetchJson<T>(path, init)).body;
}

/** The shared JSON request helper (auth, error mapping) for client modules
 *  outside this file, e.g. `lib/api3b/*` (operator MCP Plan 3b). */
export const apiRequest = request;

/** The response header a customer-filtered fan-out (and a local listing that
 *  holds mirrored legacy runs) sets, naming — comma-separated host ids — the
 *  hosts it left out because it can't say whose some of their runs are
 *  (docs/cp-customers-api.md, "Remote hosts"). */
export const HOSTS_WITHOUT_CUSTOMER_HEADER = 'X-Rupu-Hosts-Without-Customer';

/** Parse the `X-Rupu-Hosts-Without-Customer` value: comma-separated host ids,
 *  blanks dropped; `[]` when the header is absent. */
export function parseHostsWithoutCustomer(value: string | null | undefined): string[] {
  if (!value) return [];
  return value
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
}

/** A sink for the hosts a scoped request's `X-Rupu-Hosts-Without-Customer`
 *  header names (`[]` when it names none). */
export type HostsWithoutCustomerSink = (hostIds: string[]) => void;

/** `request<T>`, also handing the `X-Rupu-Hosts-Without-Customer` header to
 *  `onHosts` when the caller asked for it (the scoped list methods). A failed
 *  request reports nothing. */
async function requestMaybeReportingHosts<T>(
  path: string,
  init: RequestInit | undefined,
  onHosts: HostsWithoutCustomerSink | undefined,
): Promise<T> {
  if (!onHosts) return request<T>(path, init);
  const { body, headers } = await fetchJson<T>(path, init);
  onHosts(parseHostsWithoutCustomer(headers?.get(HOSTS_WITHOUT_CUSTOMER_HEADER)));
  return body;
}

/** The response header naming the hosts a list query left out because their
 *  rows can't report a field it reads (other than `customer`), as
 *  comma-separated `<host>:<field>` (docs/cp-api.md, `q`). */
export const HOSTS_UNFILTERABLE_HEADER = 'X-Rupu-Hosts-Unfilterable';

/** The hosts a list response says it left out. */
export interface ListHeaders {
  /** `X-Rupu-Hosts-Without-Customer`: host ids. */
  withoutCustomer: string[];
  /** `X-Rupu-Hosts-Unfilterable`: each host and the field it can't report. */
  unfilterable: { host: string; field: string }[];
}

/** Value counts per facet field over a list's scope before `q`
 *  (`field → value → rows`). */
export type ServerFacets = Record<string, Record<string, number>>;

/** A `?facets=1` answer's counts; `partial` when some remote host's rows were
 *  read one page only. */
export interface ListFacets {
  facets: ServerFacets;
  partial: boolean;
}

/** What a server-filtered list call takes beyond paging. */
export interface ListQueryOpts {
  /** The list query (`?q=`); blank sends none. */
  q?: string;
  /** Ask for `?facets=1` and receive its counts. */
  onFacets?: (f: ListFacets) => void;
  /** Receives the hosts the response says it left out. */
  onHeaders?: (h: ListHeaders) => void;
}

export function parseListHeaders(headers: Headers | undefined): ListHeaders {
  const unfilterable = (headers?.get(HOSTS_UNFILTERABLE_HEADER) ?? '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)
    .map((s) => {
      const at = s.lastIndexOf(':');
      return at < 0 ? { host: s, field: '' } : { host: s.slice(0, at), field: s.slice(at + 1) };
    });
  return { withoutCustomer: parseHostsWithoutCustomer(headers?.get(HOSTS_WITHOUT_CUSTOMER_HEADER)), unfilterable };
}

/** GET a server-filtered list: `query` plus the `q` / `facets` the options
 *  ask for. The rows come back either way; a `?facets=1` answer's counts and
 *  the left-out-host headers go to their sinks. */
async function requestList<T>(path: string, query: URLSearchParams, opts: ListQueryOpts & Cancellable): Promise<T[]> {
  if (opts.q?.trim()) query.set('q', opts.q.trim());
  if (opts.onFacets) query.set('facets', '1');
  const qs = query.toString();
  const { body, headers } = await fetchJson<T[] | { rows: T[]; facets: ServerFacets; facets_partial?: boolean }>(
    `${path}${qs ? `?${qs}` : ''}`,
    { signal: opts.signal },
  );
  opts.onHeaders?.(parseListHeaders(headers));
  if (Array.isArray(body)) return body;
  opts.onFacets?.({ facets: body.facets ?? {}, partial: body.facets_partial === true });
  return body.rows;
}

/** A list query the server could not parse: the 400 body
 *  `{error, token, code, start, end}`. */
export interface QueryErrorBody {
  error: string;
  token: number;
  code: string;
  start: number;
  end: number;
}

/** The parse error a list request failed with, or null for any other failure. */
export function queryErrorOf(e: unknown): QueryErrorBody | null {
  if (!(e instanceof ApiError) || e.status !== 400) return null;
  try {
    const b = JSON.parse(e.body) as Partial<QueryErrorBody>;
    return typeof b.error === 'string' && typeof b.token === 'number' && typeof b.code === 'string'
      ? (b as QueryErrorBody)
      : null;
  } catch {
    return null;
  }
}

/** The bytes of a finding-report export response. A non-2xx throws an
 *  `ApiError`; a `Content-Disposition` filename comes back as the `File`'s
 *  name (a `File` is a `Blob`). Lives beside `request` because these
 *  responses are binary, not JSON. */
async function exportBlob(res: Response): Promise<Blob> {
  if (!res.ok) {
    const text = await res.text().catch(() => res.statusText);
    throw new ApiError(res.status, text || res.statusText, text);
  }
  const blob = await res.blob();
  const name = parseContentDispositionFilename(res.headers.get('Content-Disposition'));
  return name ? new File([blob], name, { type: blob.type }) : blob;
}

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

export type RunStatusStr =
  | 'pending'
  | 'running'
  | 'completed'
  | 'failed'
  | 'awaiting_approval'
  | 'paused'
  | 'rejected'
  | 'cancelled';

/**
 * One parked approval gate (Task 5b-2b, spec §7). An element of
 * `RunRecord.awaiting` — a DAG run can batch-park more than one of these at
 * once (two concurrent paths each hitting a gate).
 */
export interface AwaitingGate {
  step_id: string;
  prompt?: string | null;
  since: string;
  expires_at?: string | null;
}

/** Mirrors rupu-orchestrator's persisted `run.json` record. */
export interface RunRecord {
  id: string;
  workflow_name: string;
  status: RunStatusStr;
  started_at: string;
  finished_at?: string | null;
  inputs?: Record<string, string>;
  workspace_id?: string;
  workspace_path?: string;
  transcript_dir?: string;
  /** The customer the run is attributed to (as list rows report it): the one
   *  it recorded, else (`customer_derived: true`) its project's CURRENT
   *  assignment; `null` = no customer. ABSENT when it can't be known (an
   *  unreadable assignment, a peer too old to report it) — never read absence
   *  as "no customer". */
  customer?: string | null;
  customer_derived?: boolean;
  error_message?: string | null;
  /**
   * The FULL set of currently-parked gates (Task 5b-2b, spec §7). Absent or
   * empty on a legacy/single-gate record — `awaiting_step_id` /
   * `approval_prompt` below still mirror its first (only) element for
   * back-compat. A genuine multi-gate DAG run populates this with >1
   * element; `awaiting_step_id` then names only the FIRST of them, so a
   * caller that needs to address a specific gate (approve/reject) must read
   * this array, not just the singular compat fields.
   */
  awaiting?: AwaitingGate[];
  awaiting_step_id?: string | null;
  approval_prompt?: string | null;
  awaiting_since?: string | null;
  resume_requested_at?: string | null;
  resume_mode?: string | null;
  expires_at?: string | null;
  issue_ref?: string | null;
  codename?: string;
  codename_derived?: boolean;
  [k: string]: unknown;
}

/** Mirrors `StepResultRecord` from rupu-orchestrator/src/runs.rs. */
export interface StepResultRecord {
  run_id: string;
  step_id: string;
  transcript_path?: string;
  output?: string;
  success?: boolean;
  skipped?: boolean;
  rendered_prompt?: string;
  kind?: string;
  codename?: string;
  /** True when `codename` was derived on read for a pre-codename record. */
  codename_derived?: boolean;
  items?: unknown[];
  findings?: Array<{
    codename?: string;
    codename_derived?: boolean;
    source: string;
    severity: string;
    title: string;
    body: string;
  }>;
  iterations?: number;
  resolved?: boolean;
  /** When the step's (latest) attempt started. Absent on a skipped step and
   *  on records written before the field existed. */
  started_at?: string;
  finished_at?: string;
  [k: string]: unknown;
}

/**
 * Internally-tagged event union (`type` discriminator, `snake_case`).
 *
 * Full variant set from rupu-orchestrator/src/executor/event.rs:
 *   run_started | step_started | step_working | step_awaiting_approval
 *   step_completed | step_failed | step_skipped | step_warning
 *   unit_started | unit_completed
 *   run_completed | run_failed
 *
 * Common narrowed variants below; catch-all fields on the base allow
 * callers to read any variant without exhaustive narrowing.
 */
/**
 * The concrete, fully-narrowable event variants (each has a string-literal
 * `type`). Switching on `type` over this union narrows cleanly.
 */
export type KnownRunEvent =
  | RunStartedEvent
  | StepStartedEvent
  | StepWorkingEvent
  | StepAwaitingApprovalEvent
  | StepCompletedEvent
  | StepFailedEvent
  | StepSkippedEvent
  | StepWarningEvent
  | UnitStartedEvent
  | UnitCompletedEvent
  | PanelRoundEvent
  | RunCompletedEvent
  | RunFailedEvent
  | RunPausedEvent
  | RunResumedEvent
  | StepPausedEvent
  | StepResumedEvent
  | DispatchStartedEvent
  | AgentStartedEvent;

export type RunEvent = KnownRunEvent | UnknownRunEvent;

interface RunEventBase {
  type: string;
  run_id: string;
  [k: string]: unknown;
}

export interface RunStartedEvent extends RunEventBase {
  type: 'run_started';
  event_version: number;
  workflow_path: string;
  started_at: string;
}

export interface StepStartedEvent extends RunEventBase {
  type: 'step_started';
  step_id: string;
  kind: string;
  agent?: string | null;
  codename?: string;
  /** True when the CP derived `codename` for a pre-codename run's event. */
  codename_derived?: boolean;
}

export interface StepWorkingEvent extends RunEventBase {
  type: 'step_working';
  step_id: string;
  note?: string | null;
  /** Transcript file for this (running) step. Emitted once the step's
   *  sub-run transcript path is known, so the live UI can select and tail
   *  it before any persisted step_result exists. Absent on tool-call pings. */
  transcript_path?: string | null;
}

export interface StepAwaitingApprovalEvent extends RunEventBase {
  type: 'step_awaiting_approval';
  step_id: string;
  reason: string;
}

export interface StepCompletedEvent extends RunEventBase {
  type: 'step_completed';
  step_id: string;
  success: boolean;
  duration_ms: number;
}

export interface StepFailedEvent extends RunEventBase {
  type: 'step_failed';
  step_id: string;
  error: string;
}

export interface StepSkippedEvent extends RunEventBase {
  type: 'step_skipped';
  step_id: string;
  reason: string;
}

/** A non-failing, operator-visible warning on a step (or one of its fan-out
 *  units) — e.g. a remote unit whose coverage could not be collected. It NEVER
 *  changes the step's status; `index` is absent when the warning is about the
 *  step as a whole. */
export interface StepWarningEvent extends RunEventBase {
  type: 'step_warning';
  step_id: string;
  index?: number;
  message: string;
}

export interface UnitStartedEvent extends RunEventBase {
  type: 'unit_started';
  step_id: string;
  index: number;
  unit_key: string;
  agent?: string | null;
  codename?: string;
  codename_derived?: boolean;
  transcript_path: string;
}

export interface UnitCompletedEvent extends RunEventBase {
  type: 'unit_completed';
  step_id: string;
  index: number;
  unit_key: string;
  success: boolean;
  tokens_in: number;
  tokens_out: number;
}

export interface PanelRoundEvent extends RunEventBase {
  type: 'panel_round';
  step_id: string;
  round: number;
  max_iterations: number;
  max_severity_remaining?: string | null;
}

export interface RunCompletedEvent extends RunEventBase {
  type: 'run_completed';
  status: RunStatusStr;
  finished_at: string;
}

export interface RunFailedEvent extends RunEventBase {
  type: 'run_failed';
  error: string;
  finished_at: string;
}

/** The run was paused by an operator (distinct from a terminal `cancelled`
 *  status — a paused run expects a later `RunResumed`). */
export interface RunPausedEvent extends RunEventBase {
  type: 'run_paused';
}

/** A previously paused run resumed execution. */
export interface RunResumedEvent extends RunEventBase {
  type: 'run_resumed';
}

/** The step in flight when a pause was requested stopped cooperatively at a
 *  checkpoint boundary. */
export interface StepPausedEvent extends RunEventBase {
  type: 'step_paused';
  step_id: string;
}

/** A step resumed after a prior `StepPaused`. */
export interface StepResumedEvent extends RunEventBase {
  type: 'step_resumed';
  step_id: string;
}

/** A sub-run was dispatched (its transcript path is now known). */
export interface DispatchStartedEvent extends RunEventBase {
  type: 'dispatch_started';
  sub_run_id: string;
  agent?: string | null;
  transcript_path: string;
  codename?: string;
  codename_derived?: boolean;
  provider?: string;
  model?: string;
}

/** An agent run began inside a step / fan-out unit. */
export interface AgentStartedEvent extends RunEventBase {
  type: 'agent_started';
  step_id: string;
  unit_index?: number;
  codename?: string;
  codename_derived?: boolean;
  agent: string;
  provider?: string;
  model?: string;
  agent_run_id: string;
  transcript_path: string;
}

/** Catch-all for any variant not yet narrowed above. */
export interface UnknownRunEvent extends RunEventBase {
  type: string;
  step_id?: string;
}

/**
 * A `RunEvent` tagged with a `ts` (unix-ms) and `pos` (0-based line index
 * within its own run's `events.jsonl`). History rows from `GET /api/events`
 * always carry both (the server injects them — see
 * `crates/rupu-cp/src/api/events.rs`'s `recent_events` doc comment); live SSE
 * frames from `subscribeEvents` do not, so callers merging the two streams
 * (the Events page) stamp arrival time onto live frames themselves to get
 * the same shape. `pos` (together with `ts` and `run_id`) is what lets
 * "load older" resume exactly where the last page left off even when many
 * events share one run's fallback `ts` — see `getEvents`.
 */
export type TimedRunEvent = RunEvent & { ts: number; pos?: number };

const KNOWN_EVENT_TYPES: ReadonlySet<KnownRunEvent['type']> = new Set([
  'run_started',
  'step_started',
  'step_working',
  'step_awaiting_approval',
  'step_completed',
  'step_failed',
  'step_skipped',
  'step_warning',
  'unit_started',
  'unit_completed',
  'panel_round',
  'run_completed',
  'run_failed',
  'run_paused',
  'run_resumed',
  'step_paused',
  'step_resumed',
  'dispatch_started',
  'agent_started',
]);

/**
 * Type-guard that narrows a `RunEvent` to a fully-typed `KnownRunEvent`.
 * Needed because `UnknownRunEvent.type` is `string`, so a bare `switch` on
 * `type` never removes the catch-all from the union (its fields stay `unknown`).
 * Guard first, then switch over the narrowed `KnownRunEvent`.
 */
export function isKnownRunEvent(ev: RunEvent): ev is KnownRunEvent {
  return KNOWN_EVENT_TYPES.has(ev.type as KnownRunEvent['type']);
}

// ---------------------------------------------------------------------------
// Slim run list row (returned by /api/runs and /api/runs/workflows)
// ---------------------------------------------------------------------------

/** What an autoflow recorded about the run it launched (`RunListRow.autoflow`,
 *  spec 2026-10-14). `issue_ref` comes from the run's envelope; the rest from
 *  the host's claim store, so a mirrored row may carry `issue_ref` only. */
export interface RunAutoflow {
  issue_ref?: string;
  issue_display_ref?: string;
  issue_url?: string;
  /** The claim's PR, only when its last run is this run. */
  pr_url?: string;
}

export interface RunListRow {
  codename: string;
  codename_derived: boolean;
  id: string;
  workflow_name: string;
  status: RunStatusStr;
  started_at: string;
  finished_at?: string | null;
  trigger: 'manual' | 'cron' | 'event';
  turns: number;
  duration_ms?: number | null;
  usage: UsageSummary;
  /** The customer the run is attributed to: the one it recorded, else
   *  (`customer_derived: true`) its project's CURRENT assignment; `null` = no
   *  customer. Absent ONLY on rows from a peer too old to report customers —
   *  never read absence as "no customer". */
  customer?: string | null;
  customer_derived?: boolean;
  /** Originating host id — `"local"` for runs on this CP; a remote host id
   *  for proxied runs. Absent on older server versions (treat as `"local"`). */
  host_id?: string;
  /** True on a row from the archive (`is:archived`). */
  archived?: boolean;
  /** Absent: the host can't tell. null: not an autoflow run. */
  autoflow?: RunAutoflow | null;
}

/** A failed autoflow attempt that never became a run record (or whose run was
 *  never recorded): a `cycle_failed` history event naming a workflow, or a
 *  `run_launched` whose run doesn't exist. Rides `AutoflowRunRow.attempt`. */
export interface AutoflowAttempt {
  /** The failure text, when the event carried one. */
  detail: string | null;
  cycle_id: string;
  worker: string | null;
  /** The claim's status, mapped the way the run page maps it. */
  claim_status: string | null;
}

/** One row of `GET /api/runs/autoflows/runs`: a run row (`RunListRow` with a
 *  non-null `autoflow`) or an attempt row — the same shape, zero usage, with
 *  `attempt` set and `id` the run id if the attempt had one, else the
 *  history event id. */
export type AutoflowRunRow = RunListRow & {
  attempt?: AutoflowAttempt;
  /** Attempt rows only. `false` when `id` is a run id with no run record (the
   *  server sends it; a click opens `/runs/:id`, which renders an unpersisted
   *  run from history). Absent when `id` is a history event id (that row
   *  expands in place). Never `true`: an attempt whose run was recorded is
   *  listed as the run row instead. */
  run_recorded?: boolean;
};

/** One line of `GET /api/runs/autoflows/problems`: `cycle_failed` events that
 *  name no workflow, seen within the last hour, grouped by host and subject —
 *  the event's repo, else the cycle's worker. */
export interface AutoflowProblem {
  host_id: string;
  subject_kind: 'repo' | 'worker';
  subject: string;
  /** The latest error. */
  detail: string | null;
  first_seen: string;
  last_seen: string;
  count: number;
}

// ---------------------------------------------------------------------------
// Run-graph types
// ---------------------------------------------------------------------------

/** Step-DAG node from /api/runs/:id/graph .workflow.steps */
export interface StepNodeDto {
  id: string;
  kind:
    | 'step'
    | 'for_each'
    | 'parallel'
    | 'panel'
    | 'action'
    | 'gate'
    | 'run'
    | 'split'
    | 'join'
    | 'branch';
  agent?: string | null;
  for_each?: string | null;
  parallel?: { id: string; agent: string }[] | null;
  panelists?: string[] | null;
  gate?: {
    max_iterations: number;
    until_severity: 'low' | 'medium' | 'high' | 'critical';
    fix_with: string;
  } | null;
  /** Connector action tool name, populated only for `kind === 'action'`. */
  action?: string | null;
  /** Approval-gate configuration, populated only for `kind === 'gate'` — a
   *  standalone `approval:` gate NODE. Distinct from `gate` above, which is
   *  the panel step's iteration-loop gate. */
  approval_gate?: {
    auto_approve: boolean;
    has_on_reject: boolean;
    timeout_seconds: number | null;
  } | null;
}

/**
 * Unit checkpoint from /api/runs/:id/graph .units.
 * Written when a for_each unit's agent run completes (terminal).
 */
export interface UnitCheckpoint {
  step_id: string;
  index: number;
  item: unknown;            // serde_json::Value — may be a string, object, or array
  run_id: string;
  transcript_path: string;
  output: string;
  success: boolean | null;
  finished_at: string;      // ISO-8601
  codename?: string;
  /** True when `codename` was derived on read for a pre-codename run. */
  codename_derived?: boolean;
  /** Folded server-side from the unit's `agent_started` (graph endpoint). */
  agent?: string;
  provider?: string;
  model?: string;
}

/** An agent instance's identity, folded server-side from `events.jsonl`. */
export interface AgentIdentityDto {
  codename?: string;
  /** True when `codename` was derived on read for a pre-codename run. */
  codename_derived?: boolean;
  agent?: string;
  provider?: string;
  model?: string;
}

/** `GET /api/runs/:id/children` (and the agentiflow's): every child, and
 *  whether the server's walk stopped at its cap (2000 run directories). */
export interface ChildTree {
  children: RunChild[];
  truncated: boolean;
}

export interface RunGraphResponse {
  run: RunRecord;
  /** `edges` is the workflow's real DAG (split/join/branch/next/depends_on, or
   *  the legacy linear chain), so the run graph forks where the workflow does.
   *  Optional for backward-compat: an older backend omits it and the model
   *  falls back to a linear chain. */
  workflow: { steps: StepNodeDto[]; edges?: { from: string; to: string }[] };
  step_results: StepResultRecord[];
  units: UnitCheckpoint[];
  usage?: UsageSummary;
  /** Identities folded from the WHOLE events.jsonl (the live window is capped,
   *  so early `agent_started`s fall out of it on large runs). Absent on older
   *  backends. `step_identities`: step-level agent_started by step id.
   *  `unit_identities`: step id → unit_index (stringified) → identity (also
   *  covers parallel sub-steps). `subrun_identities`: dispatch sub_run_id. */
  step_identities?: Record<string, AgentIdentityDto>;
  unit_identities?: Record<string, Record<string, AgentIdentityDto>>;
  subrun_identities?: Record<string, AgentIdentityDto>;
}

// ---------------------------------------------------------------------------
// Autoflow / agent-run list types
// ---------------------------------------------------------------------------

export interface AutoflowCycleRow {
  cycle_id: string;
  mode: string;
  worker_name?: string | null;
  started_at: string;
  finished_at: string;
  workflow_count: number;
  ran_cycles: number;
  skipped_cycles: number;
  failed_cycles: number;
  run_ids: string[];
  usage: UsageSummary;
  /** Originating host id — `"local"` for local cycles; a remote host id for
   *  proxied cycles. Absent on older server versions (treat as `"local"`). */
  host_id?: string;
}

/**
 * One actionable autoflow *event* — a launched run or an awaiting/failed
 * signal. `kind` is snake_case (`run_launched` | `awaiting_human` |
 * `awaiting_external` | `cycle_failed`). When `run_id` is present the row links
 * to the run graph.
 */
export interface AutoflowEventRow {
  event_id: string;
  cycle_id: string;
  at: string;
  kind: string;
  workflow?: string | null;
  issue_display_ref?: string | null;
  run_id?: string | null;
  status?: string | null;
  worker_name?: string | null;
  usage: UsageSummary;
  /** Turn count for the launched run. `null`/absent for non-run events
   *  (awaiting/failed signals have no turns) and on older server versions —
   *  never fabricate a `0`. */
  turns?: number | null;
  /** Run duration in milliseconds. `null`/absent for non-run events and on
   *  older server versions — never fabricate a `0`. */
  duration_ms?: number | null;
  /** Failure/error text for `cycle_failed` events. Absent for every other
   *  kind (and on older server versions). */
  detail?: string | null;
  /** Originating host id — `"local"` for local events; a remote host id for
   *  proxied events. Absent on older server versions (treat as `"local"`). */
  host_id?: string;
}

/**
 * One active autoflow *claim* — an issue the autoflow worker has leased and is
 * (or was) driving through a workflow. `status` is lowercase snake_case
 * (`await_human` | `running` | `blocked` | `complete` | `released`).
 */
export interface AutoflowClaim {
  issue_ref: string;
  issue_display_ref?: string | null;
  repo_ref: string;
  issue_title?: string | null;
  issue_url?: string | null;
  workflow: string;
  status: string;
  last_run_id?: string | null;
  last_error?: string | null;
  last_summary?: string | null;
  pr_url?: string | null;
  claim_owner?: string | null;
  lease_expires_at?: string | null;
  updated_at: string;
}

// --- Agentiflows (GET /api/agentiflows, GET /api/agentiflows/:id) ----------
// Mirrors `rupu-cp`'s `api/agentiflows.rs` wire types. Local-only for now.

/** An agentiflow run's lifecycle: it has no paused / awaiting states. */
export type AgentiflowStatus = 'running' | 'completed' | 'failed';

/** One row of `GET /api/agentiflows` (newest first). */
export interface AgentiflowRow {
  id: string;
  name: string;
  codename: string;
  /** True while the codename is derived on read (no stored one yet). */
  codename_derived: boolean;
  status: AgentiflowStatus;
  /** `goals_met` | `coverage_reached` | `budget_exhausted:<dim>` |
   *  `operator_stop[:now]` | `ceiling` | `error: <msg>` | `orphaned: …`;
   *  `null` while running. */
  stop_reason: string | null;
  rounds: number;
  goals_met: number;
  goals_total: number;
  /** `null` until the run has metered anything. */
  spent_usd: number | null;
  spent_tokens: number;
  started_at: string;
  ended_at: string | null;
  engagement_profiles: string[];
  /** `running` records only: whether the recorded coordinator pid still
   *  exists. `false` = died without finalizing. `null` otherwise. */
  runner_alive: boolean | null;
}

/** A goal's status as of the last evaluation (join to `def.goals` by `id`). */
export interface AgentiflowGoalStatus {
  id: string;
  met: boolean;
  current: number;
  target: number;
}

export interface AgentiflowRecord extends AgentiflowRow {
  trigger: string;
  runner_pid: number | null;
  goals: AgentiflowGoalStatus[];
}

export interface AgentiflowDefGoal {
  id: string;
  objective: string;
  required: boolean;
  verify_with: string | null;
  /** The goal's `target:` in words (`findings, count >= 3, verified by x`). */
  predicate: string;
  target: unknown;
}

/** The caps (`budget:`); each is absent when the definition sets none. */
export interface AgentiflowBudgetDef {
  usd?: number | null;
  tokens?: number | null;
  /** `Ns` / `Nm` / `Nh` / `Nd`. */
  wall_clock?: string | null;
  rounds?: number | null;
  soft_at?: number | null;
}

/** The definition snapshot a run started from (`agentiflow.yaml`). */
export interface AgentiflowDef {
  name: string;
  description: string | null;
  lead: string;
  engagement_profiles: string[];
  trigger: string | null;
  goals: AgentiflowDefGoal[];
  coverage: { reach: number; depth?: string | null; kinds?: string[] | null } | null;
  budget: AgentiflowBudgetDef | null;
  scope: unknown;
  pool: { agents: string[]; workflows: 'all' | string[] };
  round: {
    lead_max_turns?: number | null;
    ceiling?: { rounds?: number | null; wall_clock?: string | null } | null;
  } | null;
}

export type AgentiflowUnitState = 'pending' | 'running' | 'done' | 'failed';

export interface AgentiflowUnitStatus {
  state: AgentiflowUnitState;
  /** `done` only. */
  success?: boolean;
  /** `done` only: the unit's final answer (can be several KB). */
  output?: string;
  /** `failed` only. */
  error?: string;
}

/** One branch the lead dispatched. */
export interface AgentiflowUnit {
  unit_id: string;
  codename: string;
  codename_derived: boolean;
  /** The pool agent (or workflow) it runs; `null` on a legacy `unit.json`. */
  agent: string | null;
  /** The roster name the lead addressed it by (`recon#1`). */
  participant: string | null;
  kind: 'agent' | 'workflow';
  status: AgentiflowUnitStatus;
  pgid: number | null;
  started_at: string | null;
  /** Absolute path; read through `/api/transcript?path=`. */
  transcript_path: string | null;
}

export interface AgentiflowLeadTranscript {
  round: number;
  path: string;
}

/** `budget_state`: `ok` | `soft` | `hard:<dimension>`; `null` before any round. */
export type AgentiflowBudgetState = string;

/** One `events.jsonl` line: `ts` + `kind` (`run_started` | `round` |
 *  `run_stopped`) plus kind-specific fields (see `rupu_agentiflow::run`). */
export type AgentiflowEvent = { ts?: string; kind?: string } & Record<string, unknown>;

/** A `kind: 'round'` event, typed. `started_at`, `decision`, `goals` (the
 *  assessment the round STARTED from) and `warnings` are absent on runs that
 *  predate them. */
export interface AgentiflowRoundEvent {
  round: number;
  ts?: string;
  started_at?: string;
  decision?: string;
  goals?: { id: string; met: boolean; current: number }[];
  warnings?: string[];
  goals_met: number;
  goals_total: number;
  spent_usd: number;
  spent_tokens: number;
  outcome: string;
  error?: string;
}

/** The `round` events of `events`, in order, as `AgentiflowRoundEvent`s. */
export function roundEvents(events: AgentiflowEvent[]): AgentiflowRoundEvent[] {
  return events.filter((e) => e.kind === 'round') as unknown as AgentiflowRoundEvent[];
}

/** `ClaimView` of `GET …/board`. */
export interface ClaimView {
  key: string;
  key_known: boolean;
  owner: string;
  acquired_at: string;
  lease_expires_at: string | null;
  ended_at: string | null;
  state: 'held' | 'released' | 'expired';
}

/** `DirectiveView` of `GET …/board`. */
export interface DirectiveView {
  id: string;
  author: string;
  ts: string;
  body: string;
  /** Omitted by the server when the directive is for everyone. */
  addressed_to?: string | null;
  /** Omitted by the server while the directive stands, and for a retraction
   *  written before retractions carried a time. */
  retracted_at?: string | null;
  retracted: boolean;
}

export interface BoardView {
  claims: ClaimView[];
  directives: DirectiveView[];
  journal: boolean;
}

export type BoardResult = { kind: 'ok'; board: BoardView } | MessagesUnavailable;

/** `GET /api/agentiflows/:id/generated/:handle`. */
export interface GeneratedDefinition {
  handle: string;
  name: string;
  file_name: string;
  yaml: string;
}

/** `GET /api/agentiflows/:id`. */
export interface AgentiflowDetail {
  record: AgentiflowRecord;
  def: AgentiflowDef | null;
  budget_state: AgentiflowBudgetState | null;
  /** Oldest first. */
  events: AgentiflowEvent[];
  units: AgentiflowUnit[];
  lead_transcripts: AgentiflowLeadTranscript[];
  /** The coverage scope this engagement's assets pool under, so the Assets
   *  tab shows only its own assets. Absent when the lead's workspace can't be
   *  resolved (the tab then says so rather than showing every workspace's). */
  asset_scope?: { ws_id: string; target_id: string } | null;
}

/** The endpoint family a message space is reached through: a `run_…` id
 *  under `runs`, `ses_…` under `sessions`, `af_…` under `agentiflows`. */
export type MessageRoute = 'runs' | 'sessions' | 'agentiflows';

export type MessageKind = 'post' | 'direct' | 'broadcast' | 'directive' | 'retract' | 'operator';

/** Where a message went, decided when it was sent. */
export interface MessageDelivery {
  resolved: string[];
  undelivered?: { to: string; reason: string }[];
}

/** A receipt: `by` saw the message on its turn `turn`. */
export interface MessageSeen {
  by: string;
  turn: number;
  at: string;
}

/** One message of a space's log, with its receipts. */
export interface SpaceMessage {
  id: string;
  ts: string;
  kind: MessageKind;
  from: string;
  from_codename?: string;
  /** `null` only for an unaddressed board post (and a retraction). */
  to: string | null;
  post_kind?: string;
  body: string;
  urgent?: boolean;
  refs?: { retracts?: string; reply_to?: string };
  delivery: MessageDelivery;
  /** Where an operator message was sent from. */
  via?: 'cli' | 'cp';
  viewer?: string;
  seen: MessageSeen[];
}

export interface SpaceParticipant {
  address: string;
  codename?: string;
  agent: string;
  run_id: string;
  step_id?: string;
  unit?: string;
  kind: string;
  live: boolean;
}

/** `GET /api/{runs,sessions,agentiflows}/:id/messages`. */
export interface MessagesView {
  participants: SpaceParticipant[];
  messages: SpaceMessage[];
  /** An agentiflow from before the log: its board, in the log's shape. */
  legacy: boolean;
  space: 'present' | 'absent';
  /** The `after` of the next page; absent at the end. */
  next?: string | null;
}

/** `POST …/messages`' 202 body. */
export interface OperatorSendReply {
  id: string;
  delivery: MessageDelivery;
}

/** One frame of `GET …/messages/stream`: a message (no receipts yet), or a
 *  receipt for one sent earlier. */
export type MessageStreamFrame =
  | ({ t: 'msg' } & SpaceMessage)
  | ({ t: 'seen'; id: string } & MessageSeen);

/** A host that can't serve messages (a tunnel or bucket host, an older
 *  rupu, a read-only CP): the server's 501, with its reason. */
export interface MessagesUnavailable {
  kind: 'unavailable';
  reason: string;
}

export type MessagesResult = { kind: 'ok'; view: MessagesView } | MessagesUnavailable;
export type MessageSendResult = { kind: 'sent'; reply: OperatorSendReply } | MessagesUnavailable;

/** `p`'s value, or the 501 it failed with as `MessagesUnavailable`; any
 *  other failure is rethrown. */
async function orUnavailable<T>(p: Promise<T>): Promise<T | MessagesUnavailable> {
  try {
    return await p;
  } catch (e) {
    const failure = classifyFailure(e);
    if (failure.kind === 'unavailable') return { kind: 'unavailable', reason: failure.reason };
    throw e;
  }
}

/** Why a board can't be shown, said plainly: a control plane without the
 *  board route (the API's 404 "no API route for …", or a peer's 501 naming
 *  it) predates it; a route that answers 404 for the run itself (no such
 *  run, or not yet: a workflow child still starting) says so with its
 *  reason; a host that can't serve it (501) says so with its reason;
 *  anything else is a failed read. */
export function boardUnavailable(e: unknown): MessagesUnavailable {
  const reason = apiErrorMessage(e);
  if (e instanceof ApiError && (e.status === 404 || e.status === 501) && /no API route/i.test(reason)) {
    return { kind: 'unavailable', reason: "This control plane can't show the board (it predates the board API)." };
  }
  if (e instanceof ApiError && e.status === 404) {
    return { kind: 'unavailable', reason: `No board to show: ${reason}` };
  }
  if (e instanceof ApiError && e.status === 501) {
    return { kind: 'unavailable', reason: `This host can't show the board: ${reason}` };
  }
  return { kind: 'unavailable', reason: `Couldn't read the board: ${reason}` };
}

async function orBoardUnavailable<T>(p: Promise<T>): Promise<T | MessagesUnavailable> {
  try {
    return await p;
  } catch (e) {
    if (e instanceof ApiError && (e.status === 404 || e.status === 501)) return boardUnavailable(e);
    throw e;
  }
}

function messagesPath(route: MessageRoute, id: string): string {
  return `/api/${route}/${encodeURIComponent(id)}/messages`;
}

/** One asset from `GET /api/assets` — a node in an engagement's asset graph
 *  (a host, a service, a site, a route, a file …), profile-namespaced. */
export interface AssetRow {
  id: string;
  ws_id: string;
  project: string;
  target_id: string;
  /** Full kind, e.g. `network:service`. */
  kind: string;
  /** Owning profile (`network`). */
  profile: string;
  /** Bare kind (`service`). */
  sub_kind: string;
  /** Parent asset id (a service's host), when in the graph. */
  parent?: string;
  label: string;
  /** Coverage-depth rung reached (`enumerated`, `tested`, …). */
  depth?: string;
  /** Flattened locator coordinates: `{host, port, proto, url, path, …}`. */
  coords: Record<string, unknown>;
}

/**
 * One raw autoflow-cycle event, as embedded in `AutoflowPriorCycle.events`.
 * Mirrors `rupu_runtime::autoflow_history::AutoflowCycleEvent`'s serde shape
 * (the per-event record nested inside a cycle) — distinct from
 * `AutoflowEventRow` (the flattened dashboard-feed shape served by
 * `GET /api/runs/autoflows/events`). This is the only place a *prior* cycle's
 * `run_id` for a specific entity is recoverable from: `AutoflowCycleRecord`
 * itself carries no top-level `run_id`/`run_ids`, only this event log.
 */
export interface AutoflowCycleEventRaw {
  kind: string;
  issue_ref?: string | null;
  issue_display_ref?: string | null;
  repo_ref?: string | null;
  source_ref?: string | null;
  workflow?: string | null;
  run_id?: string | null;
  wake_id?: string | null;
  wake_event_id?: string | null;
  status?: string | null;
  detail?: string | null;
}

/**
 * One prior autoflow cycle that touched the same entity as the current run.
 * Mirrors `rupu_runtime::AutoflowCycleRecord`'s serde shape — only the
 * fields the Autoflow panel / Cycles tab render are declared; the raw JSON
 * carries a couple more (e.g. `version`), which is fine because TS doesn't
 * reject unread extra properties on values obtained from `fetch`/`JSON.parse`.
 */
export interface AutoflowPriorCycle {
  cycle_id: string;
  mode: string;
  started_at: string;
  finished_at: string;
  ran_cycles: number;
  skipped_cycles: number;
  failed_cycles: number;
  worker_name?: string | null;
  /** Raw per-event log for this cycle (omitted by the server when empty).
   *  The Cycles tab scans this for the entry matching the current run's
   *  entity to recover the `run_id`/`workflow` a prior cycle drove it with. */
  events?: AutoflowCycleEventRaw[];
}

/**
 * Autoflow-history context for a run — which entity/claim/cycle produced it,
 * prior cycles for the same entity, and (when known) which project/host it
 * ran under. Mirrors the `GET /api/runs/:id/autoflow` response built in
 * `crates/rupu-cp/src/api/runs.rs`'s `get_run_autoflow` handler.
 */
export interface AutoflowRunContext {
  repo_ref: string;
  issue_ref: string | null;
  /** Display-preferred issue/PR ref (e.g. `"42"`) — the short form. */
  entity: string | null;
  workflow_name: string;
  status: RunStatusStr;
  /** Failure detail for a blocked/failed cycle; `null` otherwise. */
  failure: string | null;
  cycle_id: string;
  /** Project workspace path the run executed in, when known. */
  workspace_path: string | null;
  /** Host id the run executed on; `null` on all current real data (see
   *  `run_resolve.rs`'s "`host_id` signal" doc comment) — forward-compatible
   *  field, always local until distributed autoflow dispatch exists. */
  host_id: string | null;
  /** The autoflow claim this run belongs to, when one is still on record. */
  claim: AutoflowClaim | null;
  /** Earlier cycles for the same entity, newest first, excluding this cycle. */
  prior_cycles: AutoflowPriorCycle[];
}

export interface AgentRunRow {
  codename: string;
  codename_derived: boolean;
  run_id: string;
  source: 'standalone' | 'session';
  agent?: string | null;
  /** Provider / model the run used (standalone: its transcript's run_start;
   *  session turn: the session's). Absent when unknown or on older servers. */
  provider?: string | null;
  model?: string | null;
  session_id?: string | null;
  trigger_source?: string | null;
  status?: string | null;
  started_at?: string | null;
  transcript_path?: string | null;
  turns: number;
  duration_ms?: number | null;
  usage: UsageSummary;
  /** The customer the run is attributed to: the one it recorded, else
   *  (`customer_derived: true`) its project's CURRENT assignment; `null` = no
   *  customer. Absent ONLY on rows from a peer too old to report customers —
   *  never read absence as "no customer". */
  customer?: string | null;
  customer_derived?: boolean;
  /** Originating host id — `"local"` for local runs; a remote host id for
   *  proxied runs. Absent on older server versions (treat as `"local"`). */
  host_id?: string;
}

export interface AutoflowDefRow {
  name: string;
  /** File stem — the identifier the workflow detail route (`/workflows/:name`)
   *  is keyed by. May differ from `name` (the parsed display name). */
  slug: string;
  trigger: string;
  /** DISPLAY ONLY — see `ScopeKind`'s doc comment. */
  scope: string;
  /** Structured scope discriminator — the correct field to read scope off
   *  of for display (the scope chip). See `ScopeKind`'s doc comment: the
   *  Enable/Disable toggle is no longer gated on this — the backend
   *  resolver it calls through
   *  (`resolve_workflow_path`/`distinct_repo_workspaces`) now always
   *  targets the same file this row displays, for every scope. */
  scope_kind?: ScopeKind;
  /** The underlying registered workspace's unique `id` for a Project row
   *  (absent for a Global row). Pass this back (with `scope_kind`) as the
   *  enable/disable endpoint's `scope_id` query param to pin the toggle to
   *  THIS row's file when another repo defines the same `name` — see
   *  `ScopeSelector`'s doc comment. */
  scope_id?: string | null;
  /** Whether `autoflow.enabled` is currently `true` in the on-disk YAML. A
   *  workflow with no `autoflow:` block at all never appears in this list at
   *  all — this only distinguishes enabled vs. disabled among rows that DO
   *  have the block. Mirrors `AutoflowDefRow.enabled` in
   *  `rupu-cp/src/api/autoflows.rs`. */
  enabled: boolean;
}

/** Response from `POST /api/autoflows/:name/enable` and `.../disable` —
 *  mirrors `SetEnabledResponse` in `rupu-cp/src/api/autoflows.rs`. */
export interface SetAutoflowEnabledResponse {
  name: string;
  enabled: boolean;
}

// ---------------------------------------------------------------------------
// Dashboard
// ---------------------------------------------------------------------------

/** The dashboard's time window. Mirrors the segmented control. */
export type DashboardRange = '7d' | '30d' | 'all';

/**
 * One host's reporting state, for the freshness strip.
 *
 * `state` is three-valued on purpose. `offline` and `unavailable` must never be
 * rendered as zeroed counts — a host that cannot report is not a host with no
 * runs.
 */
export interface HostFreshness {
  host_id: string;
  name: string;
  transport_kind: string;
  state: 'ok' | 'offline' | 'unavailable';
  /** RFC-3339. Present only when `state === 'ok'`. */
  captured_at: string | null;
  /** Cause when `state !== 'ok'`, e.g. "needs rupu >= 0.49". */
  reason: string | null;
}

/** Live, non-terminal run counts — "is anything stuck right now". */
export interface ActiveCounts {
  running: number;
  awaiting_approval: number;
  paused: number;
  pending: number;
}

/** One day-bucket of terminal outcomes, for the trend area. */
export interface TerminalBucket {
  ts: string;
  completed: number;
  failed: number;
  rejected: number;
  cancelled: number;
}

/** Runs STARTED in a bucket, split by trigger. Same day-key alignment as
 *  `TerminalBucket`. Mirrors `ThroughputBucket` in
 *  `rupu-cp/src/host/dashboard_summary.rs`. */
export interface ThroughputBucket {
  ts: string;
  manual: number;
  cron: number;
  event: number;
}

/**
 * Scalar cycle summary — the one line of cycle numbers (spec §5.5), NOT a row
 * array. Mirrors `CycleCounts` in `rupu-cp/src/host/dashboard_summary.rs`.
 * `clean`/`with_failures` are `null` when a reporting host cannot supply the
 * ran/failed breakdown (SSH today) — NEVER render `null` as a genuine 0.
 */
export interface CycleCounts {
  total: number;
  clean: number | null;
  with_failures: number | null;
}

/** The "Active now" key point (spec §5.2): the single longest currently-
 *  running run, fleet-wide. Mirrors `ActiveLongest` in
 *  `rupu-cp/src/host/dashboard_summary.rs`. */
export interface ActiveLongest {
  run_id: string;
  workflow_name: string;
  age_ms: number;
}

/**
 * One host's inventory contribution — the fleet strip beneath the ops blocks.
 * Mirrors `FleetCounts` in `rupu-cp/src/host/dashboard_summary.rs`.
 *
 * Every count is `number | null`. `null` means "this host does not report the
 * field", NOT zero — render it as an em-dash and never as a `0`.
 */
export interface FleetCounts {
  repos: number | null;
  providers_configured: number | null;
  providers_unhealthy: number | null;
  autoflows_enabled: number | null;
  autoflows_disabled: number | null;
  workers: number | null;
  claims_active: number | null;
  issues_pending: number | null;
  issues_open: number | null;
  /** True when a repo hit the per-repo issue fetch cap — `issues_open` is a floor. */
  issues_capped: boolean;
  /** RFC-3339. When the SCM/provider caches behind these numbers were filled. */
  inventory_captured_at: string | null;
}

/**
 * One host's complete dashboard contribution — aggregate-only, no row
 * arrays. Mirrors `DashboardSummary` in `rupu-cp/src/host/dashboard_summary.rs`.
 */
export interface DashboardSummary {
  /** Under a customer filter: hosts some of whose (legacy, mirrored) runs were
   *  left out because their customer can't be known. Absent when empty. */
  hosts_without_customer?: string[];
  active: ActiveCounts;
  /** The single longest-running run, or absent when nothing is running.
   *  The server omits this key entirely when `None` (`skip_serializing_if`),
   *  so treat it as optional rather than a nullable-but-always-present field. */
  active_longest?: ActiveLongest | null;
  terminal_buckets: TerminalBucket[];
  throughput_buckets: ThroughputBucket[];
  cycles: CycleCounts;
  /** `null` when this host does not report open-findings data at all (e.g.
   *  SSH — the CLI has no findings surface). `0` is a genuine zero; `null`
   *  must never be rendered as one. */
  findings_open: number | null;
  /** This host's inventory contribution. Absent on a pre-fleet host — the
   *  server's `#[serde(default)]` fills an all-null block in that case. */
  fleet: FleetCounts;
  /** RFC-3339. When this host's data was actually read. */
  captured_at: string;
}

/**
 * The dashboard payload: one fleet-wide aggregate (flattened at the top
 * level) plus per-host reporting state. Mirrors `DashboardResponse` in
 * `rupu-cp/src/api/dashboard.rs` — `summary` is `#[serde(flatten)]`ed there,
 * so every `DashboardSummary` field (`active` / `active_longest` /
 * `terminal_buckets` / `throughput_buckets` / `cycles` / `findings_open` /
 * `captured_at`) lands directly on this type rather than nested.
 */
export interface DashboardResponse extends DashboardSummary {
  hosts: HostFreshness[];
  /**
   * True when at least one host that DID report (`state === 'ok'`) omitted its
   * open-findings count. When true, `findings_open` is a partial sum across only
   * the hosts that reported it — **the UI must not present it as a fleet total**.
   */
  findings_partial: boolean;
  /**
   * Same "not reported ≠ 0" rule as `findings_partial`, applied to
   * `cycles.clean`/`cycles.with_failures`: true when at least one reporting
   * host contributed `null` for the breakdown. `cycles.total` is always a
   * complete sum regardless — only the clean/with-failures split can be partial.
   */
  cycles_partial: boolean;
  /**
   * Same "not reported ≠ 0" rule as `findings_partial`, for the fleet strip:
   * true when a reporting host contributed `null` for a count other hosts did
   * report. The strip must mark itself partial rather than present a partial
   * sum as a fleet total.
   */
  fleet_partial: boolean;
}

// ---------------------------------------------------------------------------
// Usage (the /usage spend page)
// ---------------------------------------------------------------------------

/**
 * The attribution dimension for `/api/usage?group_by=`. Mirrors `GroupBy` in
 * `rupu-cp/src/usage.rs` exactly — an unrecognized value 400s server-side
 * rather than silently falling back to a model breakdown.
 */
export type Pivot = 'model' | 'provider' | 'agent' | 'workflow' | 'host' | 'project';

/**
 * The full `GET /api/usage` response. Mirrors `UsageResponse` in
 * `rupu-cp/src/api/usage.rs`: `summary` + `breakdown` (from `UsageOverview`)
 * plus the named unpriced gap and per-host freshness that endpoint adds.
 */
export interface UsageResponse extends UsageOverview {
  unpriced: UnpricedGap;
  hosts: HostFreshness[];
}

/**
 * One run flagged by `GET /api/usage/outliers` — costs far more than its
 * workflow's own median. Mirrors `OutlierRun` in
 * `rupu-cp/src/api/usage_outliers.rs`. Local-only: this endpoint does not fan
 * out across hosts the way `/api/usage` does.
 */
export interface OutlierRun {
  /** Set when this run was priced at the global rates (its customer's layer
   *  does not resolve, or its customer is unknown) — its ratio may be wrong. */
  pricing_error?: string;
  run_id: string;
  /** What produced the run: an orchestrator `workflow` run, a standalone
   *  `agent` run, or a `session` turn. Absent on servers that predate
   *  standalone/session outliers (treat as `"workflow"`). */
  kind?: 'workflow' | 'agent' | 'session';
  /** `""` for a standalone agent run or session turn — read `agent` instead. */
  workflow_name: string;
  /** The agent a standalone run / session turn ran (the baseline agent);
   *  absent for a workflow run. */
  agent?: string | null;
  /** The session a `session` outlier belongs to — its link target. Absent for
   *  workflow and standalone rows (and on older servers). */
  session_id?: string | null;
  /** The outlier's own transcript path — the link target of an `agent` (and
   *  fallback for a `session`) outlier, which never enter the run store so
   *  `/runs/:id` can't show them. Absent for workflow rows. */
  transcript_path?: string | null;
  cost_usd: number;
  baseline_usd: number;
  ratio: number;
  /** RFC-3339. */
  started_at: string;
}

const USAGE_RANGE_DAYS: Record<'7d' | '30d', number> = { '7d': 7, '30d': 30 };

/**
 * Convert a `DashboardRange` into an explicit `since` bound for the
 * `/api/usage*` endpoints, which have no `range` concept of their own — only
 * raw `since`/`until`. `'all'` maps to the Unix epoch rather than omitting
 * `since`: the server defaults an ABSENT `since` to "last 30 days"
 * (`resolve_window` / `resolve_since` in the Rust handlers), which would
 * silently narrow 'all' down to 30 days instead of broadening it.
 *
 * Exported for testing; `now` defaults to the real clock.
 */
export function usageRangeSince(range: DashboardRange, now: number = Date.now()): string {
  if (range === 'all') return new Date(0).toISOString();
  return new Date(now - USAGE_RANGE_DAYS[range] * 86_400_000).toISOString();
}

/**
 * An explicit `[since, until]` bound for the `/api/usage*` endpoints — the
 * client-side source of truth for "what window am I looking at" (Task W2).
 * A preset (7d/30d/all) is just a window that happens to end "now"; a
 * drag-selected custom window (Task W3) is the same shape with different
 * bounds. Every usage fetch takes one of these rather than a bare
 * `DashboardRange`, so a custom window flows through the exact same code
 * path a preset does.
 */
export interface UsageWindow {
  /** RFC-3339. */
  since: string;
  /** RFC-3339. */
  until: string;
}

/**
 * Build the `UsageWindow` for a preset range, ending "now" (or the passed
 * `now`, for deterministic tests). `'all'` keeps `since` at the epoch (see
 * `usageRangeSince`'s doc comment) — unchanged behavior, just carried as an
 * explicit `until` alongside it instead of an implicit "server defaults
 * absent `until` to now".
 */
export function presetWindow(range: DashboardRange, now: number = Date.now()): UsageWindow {
  return { since: usageRangeSince(range, now), until: new Date(now).toISOString() };
}

/**
 * Build the `UsageWindow` for a drag-selected day-bucket range (Task W3) —
 * `startDay`/`endDay` are `YYYY-MM-DD` bucket labels off the graph's x-axis,
 * already ordered `startDay <= endDay` (see `resolveDragRange`). `since` is
 * the very start of `startDay`; `until` is the very end of `endDay`
 * (`23:59:59.999`) so the window is INCLUSIVE of every run on the last
 * selected day, same "whole day" granularity the graph's own buckets use.
 */
export function windowFromDayRange(startDay: string, endDay: string): UsageWindow {
  return {
    since: `${startDay}T00:00:00.000Z`,
    until: `${endDay}T23:59:59.999Z`,
  };
}

// ---------------------------------------------------------------------------
// Scope discriminator
// ---------------------------------------------------------------------------

/**
 * Structured scope discriminator — mirrors `rupu_cp::api::repo_scope::ScopeKind`.
 * Independent of the display `scope` string on the same row/detail DTO: that
 * string is a workspace path's BASENAME (for a project row) and can legally
 * equal the literal `"global"` for a project registered at a path whose last
 * segment happens to be named `global`.
 *
 * `DELETE /api/agents/:name` and `DELETE /api/workflows/:name` (and the
 * autoflow enable/disable endpoints) resolve project-aware — project-first,
 * then global, the SAME precedence the GET/list endpoints' shadowing uses —
 * so these actions are safe for every row regardless of scope; `scope_kind`
 * is no longer a gate on whether Delete/Enable/Disable renders. It's still
 * the correct field to read scope OFF of for display purposes (the scope
 * chip, and naming the layer in a delete confirmation dialog), since
 * `scope` alone can't be trusted to mean "global."
 *
 * On its own it does NOT disambiguate a name shared by two DIFFERENT repos
 * (both rows carry `scope_kind: 'project'`) — for that, pair it with
 * `scope_id` (see [`ScopeSelector`]).
 *
 * Optional on every DTO below (mirroring `AgentSummary.slug`'s pattern) so
 * literal test fixtures that predate this field don't need updating.
 */
export type ScopeKind = 'global' | 'project';

/**
 * Explicit scope target for `DELETE /api/agents/:name`, `DELETE
 * /api/workflows/:name`, and the autoflow enable/disable endpoints — mirrors
 * `rupu_cp::api::repo_scope::ScopeQuery`. Sent as `?scope_kind=&scope_id=`
 * query params so the server resolves EXACTLY the row the operator acted on
 * rather than re-deriving "the" match for a bare name, which is ambiguous
 * when two different repos define the same name (see `ScopeKind`'s doc
 * comment). `scope_id` is the row's underlying registered workspace `id`
 * (present on Project rows only — see e.g. `AgentSummary.scope_id`), NOT the
 * display `scope` string, which can collide across repos.
 */
export interface ScopeSelector {
  scope_kind: ScopeKind;
  scope_id?: string | null;
}

/** Build the `ScopeSelector` for a row/detail object that carries
 *  `scope_kind`/`scope_id`, or `undefined` when the row has no `scope_kind`
 *  at all (older fixtures) — callers pass the result straight through to
 *  `deleteAgent`/`deleteWorkflow`/`setAutoflowEnabled`, which fall back to
 *  the server's implicit (project-first) resolution when `undefined`. */
export function scopeSelectorFor(row: {
  scope_kind?: ScopeKind;
  scope_id?: string | null;
}): ScopeSelector | undefined {
  if (!row.scope_kind) return undefined;
  return { scope_kind: row.scope_kind, scope_id: row.scope_id ?? undefined };
}

/** Serialize a `ScopeSelector` to a `?scope_kind=&scope_id=` query string
 *  (including the leading `?`), or `''` when `target` is `undefined`. */
function scopeQueryString(target?: ScopeSelector): string {
  if (!target) return '';
  const q = new URLSearchParams();
  q.set('scope_kind', target.scope_kind);
  if (target.scope_id) q.set('scope_id', target.scope_id);
  return `?${q.toString()}`;
}

/** Response shape shared by `DELETE /api/agents/:name` and `DELETE
 *  /api/workflows/:name` — the resolved layer the server actually removed,
 *  which may differ from the caller's expectation if (and only if) no
 *  `ScopeSelector` was sent and the implicit resolver's project-first
 *  fallback picked a different row than intended. */
export interface DeleteResult {
  deleted: boolean;
  scope: string;
  scope_kind: ScopeKind;
}

// ---------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------

export interface AgentSummary {
  name: string;
  /**
   * File stem — the identifier `DELETE /api/agents/:name` actually operates
   * on (it removes `<slug>.md` by file stem, never by parsed frontmatter
   * `name`). Can differ from `name` for hand- or CLI-authored files; a
   * Delete action MUST pass this, never `name`, or it can 404 or remove an
   * unrelated file that happens to share that stem. Mirrors
   * `AutoflowDefRow.slug`. Optional here (falls back to `name`) so literal
   * test fixtures that predate this field don't need updating.
   */
  slug?: string;
  description?: string | null;
  provider?: string | null;
  model?: string | null;
  effort?: string | null;
  max_tokens?: number | null;
  /**
   * The agent's frontmatter `tools:` allowlist — the runtime grant a step's
   * `actions:` narrows (never extends; step-actions-enforcement design §2/§3d).
   * Always present on the wire (an empty array, not omitted, for an agent
   * whose frontmatter omits `tools:`), but kept optional here so literal test
   * fixtures that predate this field don't need updating.
   */
  tools?: string[];
  /**
   * `"global"` or a registered project's path basename. Always present on
   * the wire — the global `/api/agents` list tags every row `"global"`; the
   * per-project endpoint (`/api/projects/:wsId/agents`) tags project-local
   * defs with the project name.
   */
  scope: string;
  /** Structured scope discriminator — see `ScopeKind`'s doc comment. */
  scope_kind?: ScopeKind;
  /** The underlying registered workspace's unique `id` for a Project row
   *  (absent for a Global row). Pass this back (with `scope_kind`) via
   *  `scopeSelectorFor(agent)` to `api.deleteAgent` to pin Delete to THIS
   *  row's file when another repo defines the same `name`/`slug` — see
   *  `ScopeSelector`'s doc comment. */
  scope_id?: string | null;
  usage: UsageSummary;
  run_count: number;
  /** ISO-8601 timestamp of the agent's most recent run; `null`/absent when
   *  the agent has never run. Same name/shape as `WorkflowSummary.last_run`
   *  but NOT the same derivation: `WorkflowSummary.last_run` counts every
   *  run structurally (keyed by `workflow_name`, transcripts irrelevant),
   *  while this counts only runs whose transcripts are readable AND contain
   *  a Usage event naming this agent. A run that died before its first LLM
   *  call, or whose transcripts were pruned or live on an unreachable
   *  remote host, shows `null` here ("never ran") even though the
   *  equivalent workflow row would show a timestamp. */
  last_run?: string | null;
  /** Why this agent can't be launched, when it can't: its `tools:` names a
   *  tool no catalog tool answers to (the server's load-time check, the same
   *  one `rupu agent validate` runs; the message carries a did-you-mean).
   *  Absent for a loadable agent. */
  load_error?: string | null;
  /** The agent's frontmatter `skills:` entries (names, `*`, `project:*`).
   *  Omitted on the wire when empty. */
  skills?: string[];
  /** The agent's frontmatter `preloadSkills:` entries. Omitted when empty. */
  preload_skills?: string[];
}

export interface AgentDetail extends AgentSummary {
  system_prompt: string;
  /** Full raw agent definition file (`.md` frontmatter + body). */
  raw: string;
}

// ---------------------------------------------------------------------------
// Skills (`GET /api/skills`, `GET /api/skills/:layer/:name`)
// ---------------------------------------------------------------------------

export type SkillLayer = 'global' | 'project';

/** One installed skill, as `rupu skill list` reports it. */
export interface SkillRow {
  name: string;
  layer: SkillLayer;
  /** `invalid` when the entry did not load; `error` says why. */
  status: 'ok' | 'invalid';
  description: string | null;
  error: string | null;
  warnings: string[];
  stamp: string | null;
  /** The install source record's `source`; `null` for a hand-placed skill. */
  source: string | null;
  /** The other layer installs a skill of the same name. */
  both_layers: boolean;
}

/** `GET /api/skills`: the rows, and each layer the server could not read. */
export interface SkillsListing {
  skills: SkillRow[];
  warnings: string[];
}

/** One skill in full. */
export interface SkillDetail extends SkillRow {
  path: string;
  license: string | null;
  compatibility: string | null;
  /** The skill's `allowed-tools` as written. Informational, never a grant. */
  allowed_tools: string[];
  /** The rupu tools `allowed_tools` maps to. */
  mapped_tools: string[];
  disable_model_invocation: boolean;
  metadata: Record<string, string>;
  /** Files in the skill directory, `SKILL.md` excluded. */
  files: string[];
  content_hash: string | null;
  /** The `SKILL.md` body; `null` when the skill did not load. */
  body: string | null;
  source_record: unknown | null;
  /** Why the install record could not be read; `source` is then `null`. */
  source_error: string | null;
}

/** The names a skill picker offers: valid skills, deduplicated across layers.
 *  A name installed in both layers is offered layer-qualified (`global:pdf`,
 *  `project:pdf`): the server refuses the bare name as ambiguous. */
export function skillNamesOf(rows: SkillRow[]): string[] {
  const names = rows
    .filter((s) => s.status === 'ok')
    .map((s) => (s.both_layers ? `${s.layer}:${s.name}` : s.name));
  return [...new Set(names)].sort();
}

/** Launch/session-start skill entries, as body keys only when non-empty. */
export interface SkillEntries {
  skills?: string[];
  preload_skills?: string[];
}

function skillKeys(opts: SkillEntries): SkillEntries {
  return {
    skills: opts.skills?.length ? opts.skills : undefined,
    preload_skills: opts.preload_skills?.length ? opts.preload_skills : undefined,
  };
}

// ---------------------------------------------------------------------------
// MCP tool catalog (workflow-step editor connector cards)
// ---------------------------------------------------------------------------

/** One tool of the catalog (`GET /api/tools`, spec W4 §3.4). */
export interface ToolSpec {
  name: string;
  /** Legacy names the tool still answers to (`findings.record` for
   *  `findings.report`). */
  aliases: string[];
  /** `core` for the core fs/shell tools, else the name's first segment;
   *  `null` for the legacy unqualified dispatch names. */
  namespace: string | null;
  effect: 'read' | 'record' | 'write' | 'external' | 'spawn';
  /** Services the tool can't run without (`scm`, `findings`, …). */
  needs: string[];
  description: string;
  input_schema: unknown;
  /** Whether an `action:` workflow step may call it. */
  action_eligible: boolean;
}

/** A connector tool (`scm.*`, `issues.*`, `github.*`, `gitlab.*`): one that
 *  acts through the SCM registry — what a step's `actions:` narrows (mirrors
 *  `rupu_tools::ToolDescriptor::is_connector`). */
export function isConnectorTool(t: ToolSpec): boolean {
  return t.needs.includes('scm');
}

/** The catalog tool `name` is: its canonical name or one of its aliases. */
export function findTool(tools: ToolSpec[], name: string | undefined): ToolSpec | undefined {
  if (!name) return undefined;
  return tools.find((t) => t.name === name || t.aliases.includes(name));
}

// ---------------------------------------------------------------------------
// Workflows
// ---------------------------------------------------------------------------

export interface WorkflowSummary {
  name: string;
  /** DISPLAY ONLY — see `ScopeKind`'s doc comment. */
  scope: string;
  scope_kind?: ScopeKind;
  /** The underlying registered workspace's unique `id` for a Project row
   *  (absent for a Global row). Pass this back (with `scope_kind`) via
   *  `scopeSelectorFor(workflow)` to `api.deleteWorkflow`/
   *  `api.setAutoflowEnabled` to pin the action to THIS row's file when
   *  another repo defines the same `name` — see `ScopeSelector`'s doc
   *  comment. */
  scope_id?: string | null;
  usage: UsageSummary;
  run_count: number;
  last_run?: string | null;
  /** `null`/absent when the workflow has no top-level `autoflow:` block at
   *  all (a plain, manually-launched workflow); `true`/`false` mirroring
   *  the on-disk `autoflow.enabled` when it does — both enabled AND
   *  disabled autoflows carry a boolean here, so the row can offer an
   *  Enable/Disable toggle in either direction (reuses
   *  `api.setAutoflowEnabled`, the same call `AutoflowsDefs.tsx` uses).
   *  Drives the "Autoflow" badge: render it whenever this is not
   *  null/undefined. Optional/nullable so literal test fixtures that
   *  predate this field don't need updating (treated as "not an
   *  autoflow"). Mirrors `AutoflowDefRow.enabled`. */
  autoflow_enabled?: boolean | null;
}

export interface WorkflowDetail {
  /** Parsed Workflow object — typed loosely; the UI inspects what it needs.
   *  Does NOT carry `scope`/`scope_kind` — those are resolved by the detail
   *  loader (which layer `GET /api/workflows/:name` found the file in), not
   *  parsed from the YAML itself, and are surfaced as sibling top-level
   *  fields below instead. */
  workflow: Record<string, unknown>;
  yaml: string;
  usage?: UsageSummary;
  /** Resolved layer's display scope (`"global"` or a project's path
   *  basename) — DISPLAY ONLY, see `ScopeKind`'s doc comment. */
  scope?: string;
  /** Structured scope discriminator — see `ScopeKind`'s doc comment. */
  scope_kind?: ScopeKind;
  /** The underlying registered workspace's unique `id` for a Project-scoped
   *  resolution (absent/`null` for Global). See `ScopeSelector`'s doc
   *  comment. */
  scope_id?: string | null;
}

/** Permission mode a launched run starts in. */
export type LaunchMode = 'ask' | 'bypass' | 'readonly';

/** Response from workflow and agent run endpoints. */
export interface LaunchResult {
  run_id: string;
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

/**
 * One point on the aggregated per-turn usage timeline.
 * `turn` is a 1-based global index across all of a run's steps (or a session's
 * runs); `label` is the step_id (runs) / run_id (sessions) the turn belongs to.
 */
export interface UsageTimelinePoint {
  turn: number;
  label: string;
  tokens_in: number;
  tokens_out: number;
  tokens_cached: number;
  /** Cache writes; absent from CPs that predate the field. */
  tokens_cache_write?: number;
  /** When the call finished (RFC 3339). Absent for turns read from a
   *  transcript with no usage-ledger row (runs that predate the ledger), and
   *  from CPs that predate the field. */
  at?: string;
  /** The transcript file this turn is in. */
  transcript?: string;
  /** 1-based: the N-th model call (non-compaction `usage` event) of that
   *  transcript. Absent for a compaction call. */
  transcript_turn?: number;
}

/**
 * `GET /api/runs/:id/usage` — a run's live usage (spec 2026-09-29 §5.3).
 * `points` is an append-only tail of the per-turn series: `points_from` is the
 * index of `points[0]` in the full series (0 unless the request's
 * `since`+`epoch` matched the run's current epoch).
 */
export interface RunUsageResponse {
  summary: UsageSummary;
  /** Per step id (`""` = unattributed). */
  steps: Record<string, UsageSummary>;
  turns: number;
  /** Some transcripts were not readable on this CP (remote host not yet mirrored). */
  partial: boolean;
  /** Decimal string — the server's u64 epoch exceeds JS's 2^53 safe-integer range. */
  epoch: string;
  points_from: number;
  points: UsageTimelinePoint[];
}

/** What a run launched: `subagent` (in-process), `agent` (its own process)
 *  or `workflow`. */
export type ChildKind = 'subagent' | 'agent' | 'workflow';

/** `interrupted`: its parent paused or crashed; the run that continues the
 *  parent continues it under the same handle. */
export type ChildState = 'pending' | 'running' | 'done' | 'failed' | 'abandoned' | 'interrupted';

/**
 * One child of a run — `ChildDto` in `rupu-cp/src/api/children.rs`. Covers
 * the run's own children, every step agent run's, and theirs:
 * `parent_run_id` names the run that launched it.
 */
export interface RunChild {
  /** `null` for a legacy sub-agent (pre-ledger, read from `sub/`). */
  handle: string | null;
  kind: ChildKind;
  name: string;
  run_id: string;
  parent_run_id: string;
  depth: number;
  codename: string | null;
  address: string | null;
  status: ChildState;
  success: boolean | null;
  error: string | null;
  tokens: { input: number; output: number } | null;
  duration_ms: number | null;
  started_at: string | null;
  finished_at: string | null;
  transcript_path: string | null;
  legacy: boolean;
  /** The agentiflow round that launched it; absent when unknown. */
  round?: number;
  /** A workflow the lead generated (its YAML is at `…/generated/:handle`). */
  generated?: boolean;
  output_excerpt?: string;
}

export interface SessionSummary {
  codename: string;
  codename_derived: boolean;
  session_id: string;
  agent_name: string;
  model: string;
  status: unknown;
  total_turns: number;
  created_at: string;
  updated_at: string;
  active_run_id?: string | null;
  target?: string | null;
  scope: string;
  provider_name?: string;
  total_tokens_in?: number;
  total_tokens_out?: number;
  total_tokens_cached?: number;
  usage?: UsageSummary;
  last_error?: string | null;
  /** The customer the session is attributed to: the one it recorded, else
   *  (`customer_derived: true`) its project's CURRENT assignment; `null` = no
   *  customer. Absent ONLY on rows from a peer too old to report customers —
   *  never read absence as "no customer". */
  customer?: string | null;
  customer_derived?: boolean;
  /** Originating host id — `"local"` for local sessions; a remote host id for
   *  proxied sessions. Absent on older server versions (treat as `"local"`). */
  host_id?: string;
  /** The registered workspace the session runs in; empty when it has none. */
  workspace_id?: string;
  /** The session's permission mode (`readonly` / `ask` / `bypass`, …). Absent
   *  from an older server. An `ask` session can't be hibernated. */
  permission_mode?: string;
}

/**
 * One turn-run row in a session's conversation — returned by
 * `GET /api/sessions/:id/runs`. `status` is `null`/absent while the run is
 * in-flight; terminal values are `"ok"` | `"error"` | `"aborted"`.
 */
export interface SessionRunRow {
  run_id: string;
  prompt: string;
  transcript_path: string;
  status?: string | null;
  started_at?: string | null;
  completed_at?: string | null;
  tokens_in: number;
  tokens_out: number;
  tokens_cached: number;
  duration_ms: number;
  error?: string | null;
}

// ---------------------------------------------------------------------------
// Hosts
// ---------------------------------------------------------------------------

export type HostTransportKind = 'local' | 'http_cp' | 'tunnel' | 'ssh' | 'bucket';
export type HostStatus = 'online' | 'offline' | 'stale';

export interface HostCapabilities {
  backends: string[];
  scm_hosts: string[];
  permission_modes: string[];
}

/** JSON view of one registered host, enriched with live health data.
 *  Mirrors `HostView` from rupu-cp/src/api/hosts.rs. */
export interface HostView {
  id: string;
  name: string;
  transport_kind: HostTransportKind;
  base_url?: string;
  status: HostStatus;
  version?: string;
  capabilities?: HostCapabilities;
  active_run_count: number;
  last_seen_at?: string;
}

/**
 * Store-only view of one registered host — no live health data, no probe.
 * Mirrors `RegisteredHostView` from `rupu-cp/src/api/hosts.rs`. Backs
 * `GET /api/hosts/registered`: a pure store read that returns promptly even
 * when every registered remote is unreachable, for callers (the dashboard)
 * that need the host list before deciding which ones to ask for data.
 */
export interface RegisteredHostView {
  id: string;
  name: string;
  transport_kind: HostTransportKind;
}

// ---------------------------------------------------------------------------
// Workers
// ---------------------------------------------------------------------------

export interface WorkerCapabilities {
  backends?: string[];
  scm_hosts?: string[];
  permission_modes?: string[];
}

export interface WorkerRecord {
  version: number;
  worker_id: string;
  kind: string;
  name: string;
  host: string;
  capabilities: WorkerCapabilities;
  registered_at: string;
  last_seen_at: string;
}

/**
 * A worker record enriched with run-activity attribution (returned by
 * `GET /api/workers`). The base `WorkerRecord` fields are flattened in; the
 * extra fields summarize the runs whose `worker_id` matches this worker.
 */
export interface WorkerView extends WorkerRecord {
  /** Runs currently Running / Pending / AwaitingApproval for this worker. */
  active_run_count: number;
  /** Every run ever attributed to this worker. */
  total_run_count: number;
  /** Most recent run `started_at`, or null when the worker has no runs. */
  last_run_at?: string | null;
}

// ---------------------------------------------------------------------------
// Coverage
// ---------------------------------------------------------------------------

export interface CoverageSummary {
  /** Owning workspace id — target_ids can collide across workspaces. */
  ws_id: string;
  /** Workspace path basename — group/attribution key. */
  project: string;
  target_id: string;
  assertion_lines: number;
  has_catalog: boolean;
  findings: number;
}

/** Evidence attached to a `ConcernAssertion`. */
export interface AssertionEvidence {
  summary: string;
  line_ranges: number[][];
}

/**
 * One concern assertion from the per-target coverage JSONL.
 * `status` is snake_case on the wire; map via `normAssertionStatus`.
 */
export interface ConcernAssertion {
  concern_id: string;
  file_path: string;
  /** Raw wire value — use `normAssertionStatus` to map to the display union. */
  status: string;
  evidence: AssertionEvidence;
  declared_by: unknown;
  declared_at: string;
}

/** Normalised assertion status — tolerant of unknown future values. */
export type AssertionStatus = 'clean' | 'finding' | 'examined' | 'not_applicable' | 'unknown';

export function normAssertionStatus(raw: string): AssertionStatus {
  switch (raw.toLowerCase()) {
    case 'clean':          return 'clean';
    case 'finding':        return 'finding';
    case 'examined':       return 'examined';
    case 'not_applicable': return 'not_applicable';
    default:               return 'unknown';
  }
}

/** Severity levels for findings — matches the `sev.*` Tailwind palette. */
export type FindingSeverity = 'critical' | 'high' | 'medium' | 'low' | 'info';

const SEV_ORDER: FindingSeverity[] = ['critical', 'high', 'medium', 'low', 'info'];

export function normFindingSeverity(raw: string): FindingSeverity {
  const v = raw.toLowerCase() as FindingSeverity;
  return SEV_ORDER.includes(v) ? v : 'info';
}

/** Severity sort key: lower = more severe (for ascending sort). */
export function sevRank(s: FindingSeverity): number {
  return SEV_ORDER.indexOf(s);
}

/** Evidence attached to a `FindingRecord`. */
export interface FindingEvidence {
  rationale: string;
  code_excerpt?: string | null;
  references?: string[];
}

/** One finding record from the per-target findings JSONL. */
export interface FindingRecord {
  id: string;
  file_path?: string | null;
  line_range?: [number, number] | null;
  scope: unknown;
  summary: string;
  /** Raw wire value — use `normFindingSeverity` to get a `FindingSeverity`. */
  severity: string;
  concern_id?: string | null;
  evidence: FindingEvidence;
  declared_by: unknown;
  declared_at: string;
  /** Deep link to the finding's location on the SCM's web UI (a GitHub /
   *  GitLab blob URL at the recorded lines). NOT pinned to a commit: it
   *  follows the branch recorded when the project was registered, so it can
   *  drift as that branch moves. Absent when the project has no recognized
   *  remote (github.com, gitlab.com, or a self-hosted host named by a global
   *  `[scm.<account>].base_url`) or the finding has no file. */
  permalink?: string | null;
  target_ref?: string | null;
  profile?: 'full' | 'summary';
  report_summary?: ReportSummary | null;
  report?: FindingReport | null;
  /** The finding's tags (normalized, sorted); absent on rows from an older server. */
  tags?: string[];
}

/** Severity rollup for a set of findings — matches the `GET /api/findings`
 *  summary block. `total` is the count across every severity. */
export interface FindingsSummary {
  total: number;
  critical: number;
  high: number;
  medium: number;
  low: number;
  info: number;
}

/** One finding row from `GET /api/findings` — a `FindingRecord` flattened with
 *  its provenance keys (`ws_id` / `project` / `target_id`) at the top level. */
export interface FindingOut extends FindingRecord {
  codename: string;
  codename_derived: boolean;
  ws_id: string;
  project: string;
  target_id: string;
  workflow_name?: string | null;
  /** The customer the finding's project is CURRENTLY assigned to (findings
   *  record none); `null` = no customer. */
  customer?: string | null;
}

/** Finding detail with evidence status — response from `GET /api/findings/:id`. */
export interface FindingDetail extends FindingOut {
  evidence_status: ClaimState[];
  /** The finding's tag changes, oldest first. */
  tag_history: TagEvent[];
  /** false when the project's tag log couldn't be read: tags are read-only. */
  tags_editable: boolean;
}

export type TagActor =
  | { kind: 'agent'; run_id: string; model: string; surface: string; codename?: string; agent?: string; provider?: string }
  | { kind: 'operator'; user: string; via: 'cli' | 'cp' };
export interface TagEvent { id: string; finding_id: string; op: 'add' | 'remove'; tag: string; by: TagActor; at: string }
export interface TagOutcome { finding_id: string; before: string[]; after: string[] }
export interface WorkspaceTagResult { ws_id: string; outcomes?: TagOutcome[]; error?: string }
export interface TagAcrossResult { workspaces: WorkspaceTagResult[]; unknown: string[] }
export interface TagCount { tag: string; count: number }

/** Response from `GET /api/findings` — the severity-sorted cross-project
 *  findings list plus the severity rollup. */
export interface FindingsResponse {
  findings: FindingOut[];
  summary: FindingsSummary;
  /** Values in use per query field (`severity` always lists all five,
   *  critical first), with counts — what the query bar suggests. */
  facets: Record<string, { value: string; count: number }[]>;
  /** Workspaces whose tag log couldn't be read — tag filters may miss their
   *  findings. `project` is the workspace's project name (as `FindingOut.project`),
   *  present even when none of its rows is in the answer. */
  tags_unavailable: { ws_id: string; project: string }[];
}

/** A finding-report export format — `?format=` on the per-finding endpoint and
 *  `format` in the project-report body. */
export type FindingExportFormat = 'md' | 'html' | 'pdf';

/** Body of `POST /api/findings/export`. The server refuses unknown fields, and
 *  an empty `ids` means "no restriction" (everything), so callers narrowing to
 *  a chosen set must send at least one id — or omit the field on purpose. */
export interface FindingsExportBody {
  format: FindingExportFormat;
  title?: string;
  ids?: string[];
  ws_id?: string;
  run_id?: string;
  min_severity?: string;
  owner?: string;
  cwe?: string;
  include_summaries?: boolean;
  split?: boolean;
}

/** The file name a `Content-Disposition` header offers (`filename*=UTF-8''…`
 *  first, else `filename="…"`, else an unquoted token), reduced to its base
 *  name so a path can never steer the save location. `null` when there is no
 *  usable name. */
export function parseContentDispositionFilename(header: string | null | undefined): string | null {
  if (!header) return null;
  const clean = (raw: string): string | null => {
    const base = (raw.split(/[\\/]/).pop() ?? '').trim();
    return base && base !== '.' && base !== '..' ? base : null;
  };
  const star = /\bfilename\*\s*=\s*[^']*'[^']*'([^;]+)/i.exec(header);
  if (star) {
    try {
      const name = clean(decodeURIComponent(star[1].trim()));
      if (name) return name;
    } catch {
      // malformed percent-encoding: fall through to the plain filename
    }
  }
  const quoted = /\bfilename\s*=\s*"([^"]*)"/i.exec(header);
  if (quoted) return clean(quoted[1]);
  const token = /\bfilename\s*=\s*([^;\s"]+)/i.exec(header);
  return token ? clean(token[1]) : null;
}

/** Touch strength, strongest last — matches rupu-coverage's `TouchStrength`. */
export type TouchStrength = 'glob' | 'cmd' | 'grep' | 'read' | 'edit';

/**
 * Aggregated per-file touch record (heatmap row) from `file_views`.
 * `strongest` is the highest touch seen on this path; `read_lines` is loose
 * (the wire is `[start,end]` pairs but the UI only counts them).
 */
export interface FileView {
  path: string;
  strongest: string;
  touch_modes?: string[];
  read_lines: number[][];
  grep_matches: number;
  edits: number;
  first_at?: string;
  last_at: string;
  touched_by?: unknown[];
}

export interface CoverageDetail {
  ws_id?: string;
  project?: string;
  target_id: string;
  assertion_lines: number;
  has_catalog: boolean;
  assertions: ConcernAssertion[];
  findings: FindingRecord[];
  /** Per-file heatmap; may be absent for targets without a file ledger. */
  files?: FileView[];
}

// ── Coverage: concerns / catalog / audit / templates ──────────────────────

export interface CoverageConcern {
  id: string;
  name: string;
  description: string;
  severity: string; // lowercase: info|low|medium|high|critical
  applicable_globs: string[];
  min_strength: string;
  references: string[];
  tags: string[];
}

export interface TemplateSummary {
  name: string;
  version: number;
  description: string;
  concern_count: number;
  severity_breakdown: Record<string, number>;
}

export interface TemplateDetail {
  name: string;
  version: number;
  description: string;
  references: string[];
  concerns: CoverageConcern[];
  includes: string[];
}

export interface FlatCatalog {
  concerns: CoverageConcern[];
  sources: Record<string, string>;     // concern_id → template name / "inline"
  render_modes: Record<string, string>; // concern_id → full|index|auto
}

export interface ConcernCoverage {
  concern_id: string;
  name: string;
  severity: string;
  in_scope_files: string[];
  asserted_files: string[];
  gap_files: string[];
  clean: number;
  findings: number;
  examined: number;
  not_applicable: number;
}

export interface FileCoverage {
  path: string;
  strongest_touch: string;
  asserted_concerns: string[];
  missing_concerns: string[];
}

export interface CrossModelEntry {
  concern_id: string;
  file_path: string;
  model_statuses: [string, string][];
  disagreement: boolean;
}

export interface SerendipitousCluster {
  theme: string;
  finding_ids: string[];
  count: number;
}

export interface AuditReport {
  target_id: string;
  concerns: ConcernCoverage[];
  files: FileCoverage[];
  cross_model: CrossModelEntry[];
  serendipitous: SerendipitousCluster[];
  total_concerns: number;
  complete_concerns: number;
  total_gap_files: number;
}

// ── Coverage: runs + diff ─────────────────────────────────────────────────

export interface RunListEntry {
  run_id: string;
  started_at: string;
  model: string;
  surface: string; // lowercase: workflow|agent|autoflow|session
  cells_asserted: number;
  findings: number;
  files_touched: number;
}

export interface CellRef {
  concern_id: string;
  file_path: string;
  status: string; // snake_case: clean|finding|examined|not_applicable
}

export interface VerdictFlip {
  concern_id: string;
  file_path: string;
  base_status: string;
  compare_status: string;
  high_signal: boolean;
}

export interface FindingThemeRef {
  concern_id: string | null;
  theme: string;
}

export interface RunDiff {
  base_runs: string[];
  compare_runs: string[];
  newly_asserted: CellRef[];
  no_longer_asserted: CellRef[];
  verdict_flips: VerdictFlip[];
  findings_appeared: FindingThemeRef[];
  findings_disappeared: FindingThemeRef[];
  newly_touched: string[];
  no_longer_touched: string[];
}

// ---------------------------------------------------------------------------
// Config (CP Settings)
// ---------------------------------------------------------------------------

/** Provenance source for one resolved config key — mirrors `rupu_config::KeySource`. */
export type KeySource = 'global' | 'customer' | 'project' | 'default';

/** Mirrors `rupu_config::KeyProvenance` — where a resolved key's value came
 *  from, and whether it is enforced by the global `[policy].lock` list. */
export interface KeyProvenance {
  source: KeySource;
  locked: boolean;
  /** Which layer's `[policy].lock` names this key (absent when unlocked). */
  locked_by?: 'global' | 'customer';
}

/** Runtime status block on `GET /api/config` — no secret VALUE is ever
 *  present, only `token_set: bool`. */
export interface ConfigRuntimeStatus {
  bind: string;
  token_set: boolean;
  restart_required_keys: string[];
}

/**
 * `GET /api/config` response. `effective` is the resolved `rupu_config::Config`
 * serialized loosely (the UI reads only the dotted keys it renders);
 * `provenance` is keyed by the same dotted paths used in a `patch` body.
 * `raw_global` / `raw_project` are the raw TOML text for each layer (used by
 * the Task 5 Raw tab); `raw_project` is `null` when no `?project=` was given
 * or that layer has no file yet.
 */
export interface ConfigView {
  effective: Record<string, unknown>;
  provenance: Record<string, KeyProvenance>;
  raw_global: string;
  raw_project: string | null;
  /** The customer layer's raw TOML (`?customer=`, or the project's customer);
   *  `null` when there is no customer or its layer has no file yet. */
  raw_customer?: string | null;
  /** The customer in play: the `?customer=` one, or the project's. */
  customer?: CustomerRef | null;
  /** The customer layer's `[policy].lock`, as written. */
  customer_lock?: string[];
  /** Set when a layer is malformed. The raw text is still served so the
   *  editor can fix it, and `effective` comes from the layers that still
   *  resolve — `layer_error_kept` says which. */
  layer_error?: string | null;
  /** With `layer_error`: `global_customer` when only the project layer is
   *  broken and its customer's layer still resolves; `global` otherwise (a
   *  broken customer layer drops the project layer too). */
  layer_error_kept?: 'global' | 'global_customer';
  cp: Record<string, unknown>;
  status: ConfigRuntimeStatus;
}

/** Body for `PUT /api/config/global` and `PUT /api/config/project/:id` — either
 *  the full raw TOML text, or a flat `dotted.key -> value` patch. Exactly one
 *  should be set. */
export interface ConfigWriteBody {
  raw?: string;
  patch?: Record<string, unknown>;
}

export interface ConfigWriteResult {
  ok: boolean;
  restart_required?: string[];
}

// ---------------------------------------------------------------------------
// AI generation
// ---------------------------------------------------------------------------

export interface GeneratedDef {
  raw: string;
  provider: string;
  model: string;
  attempts: number;
}

export interface GenerateBody {
  description: string;
  provider?: string;
  model?: string;
}

export interface ProviderModels {
  provider: string;
  models: string[];
  is_default: boolean;
}

// ---------------------------------------------------------------------------
// Filesystem browse
// ---------------------------------------------------------------------------

export interface FsEntry { name: string; path: string; }
export interface BrowseResult { path: string; parent: string | null; dirs: FsEntry[]; }

// ---------------------------------------------------------------------------
// Repos
// ---------------------------------------------------------------------------

/** One repository entry from `GET /api/repos`. */
export interface RepoEntry {
  platform: string;
  /**
   * Which configured account this repo came from (multi-account fan-out tag).
   *
   * Optional because TypeScript types are not runtime-checked: an older
   * server binary serving a newer web bundle sends no `account`, and a
   * required field would be a type that lies. The server always sends it.
   */
  account?: string;
  repo: string; // "owner/name"
  default_branch: string;
  private: boolean;
}

// ---------------------------------------------------------------------------
// Model catalog (spec 2026-09-30 model-limits discovery §8)
// ---------------------------------------------------------------------------

/** One model from `GET /api/models`. A limit is null when unknown. */
export interface CatalogModel {
  id: string;
  input_tokens: number | null;
  output_tokens: number | null;
  source: 'live' | 'custom' | 'baked-in';
  /** A price resolves for the model; `false` = its usage would show no cost
   *  (the built-in price table is behind the provider). Absent from older servers. */
  priced?: boolean;
}

/** One provider block from `GET /api/models`. */
export interface CatalogProvider {
  provider: string;
  fetched_at: string | null;
  stale: boolean;
  models: CatalogModel[];
}

/** One provider's result from `POST /api/models/refresh`. */
export interface RefreshOutcome {
  provider: string;
  ok: boolean;
  count: number;
  error?: string;
}

// ---------------------------------------------------------------------------
// Customers
// ---------------------------------------------------------------------------

/** A customer's tint: its explicit color, else derived from the slug. */
export interface TintDto {
  light: string;
  dark: string;
}

/** What a row shows about its customer. */
export interface CustomerRef {
  slug: string;
  name: string;
  tint: TintDto;
  archived: boolean;
}

/** `GET /api/customers/:slug` → `customer`, and the body of the writes. */
export interface CustomerDto {
  slug: string;
  name: string;
  notes: string | null;
  contact: string | null;
  /** The explicit color, when one was set (else `tint` is derived). */
  color: string | null;
  tint: TintDto;
  archived: boolean;
  created_at: string;
}

export interface CustomerRollup {
  projects: number;
  run_count: number;
  usage: UsageSummary;
  findings_open: number;
  last_active: string | null;
  /** Hosts whose (legacy, mirrored) runs were left out because their customer
   *  can't be known. Absent when empty. */
  hosts_without_customer?: string[];
}

/** The provider account a customer's runs default to. */
export interface DefaultAccount {
  account: string;
  locked_by: 'global' | 'customer' | null;
  /** True when the value is the global one. */
  inherited: boolean;
}

/** A row of `GET /api/customers`. */
export interface CustomerRow extends CustomerDto {
  rollup: CustomerRollup;
  default_account: DefaultAccount | null;
  /** Set when the customer's config layer does not resolve. */
  layer_error?: string | null;
}

/** `GET /api/customers/:slug`. */
export interface CustomerDetail {
  customer: CustomerDto;
  rollup: CustomerRollup;
  projects: ProjectRow[];
  default_account: DefaultAccount | null;
  layer_error: string | null;
  /** The customer's `config.toml` as the CP resolves it (home shown as `~`). */
  config_path: string;
}

/** The `customer` list param: a slug, `'none'` (work with no customer), or
 *  `null`/absent (all customers — the param is omitted). */
export type CustomerScope = string | 'none' | null;

export interface NewCustomerBody {
  slug: string;
  name: string;
  notes?: string;
  contact?: string;
  color?: string;
}

/** Absent fields stay; `''` clears `notes` / `contact` / `color`. */
export interface CustomerPatch {
  name?: string;
  notes?: string;
  contact?: string;
  color?: string;
}

/** The body of a 409 from `DELETE /api/customers/:slug` (parse `ApiError.body`). */
export interface CustomerConflict {
  error: string;
  projects: { ws_id: string; path: string }[];
}

/** The conflict a `DELETE /api/customers/:slug` 409 carries (the projects
 *  still assigned), parsed from the `ApiError`'s raw body; `null` for any
 *  other error, a non-JSON body, or a body without a `projects` array.
 *  Malformed project entries are dropped. */
export function parseCustomerConflict(e: unknown): CustomerConflict | null {
  if (!(e instanceof ApiError) || e.status !== 409) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(e.body);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== 'object') return null;
  const obj = parsed as Record<string, unknown>;
  if (!Array.isArray(obj.projects)) return null;
  const projects = obj.projects.flatMap((p: unknown) => {
    if (!p || typeof p !== 'object') return [];
    const { ws_id, path } = p as Record<string, unknown>;
    return typeof ws_id === 'string' && typeof path === 'string' ? [{ ws_id, path }] : [];
  });
  return { error: typeof obj.error === 'string' ? obj.error : '', projects };
}

/** Append `customer=<slug|none>` to a list query — only when scoped. */
function setCustomer(q: URLSearchParams, customer?: CustomerScope): void {
  if (customer) q.set('customer', customer);
}

// ---------------------------------------------------------------------------
// Launch preview
// ---------------------------------------------------------------------------

/** `POST /api/launch/preview` — exactly one of `workflow` / `agent`. */
export interface PreviewBody {
  workflow?: string;
  agent?: string;
  working_dir?: string;
  /** Same selector as the launch bodies; exclusive with `working_dir`. */
  scope_kind?: string;
  scope_id?: string;
  host?: string;
}

/** One account a run would authenticate as. */
export interface ManifestEntry {
  role: 'provider' | 'fallback' | 'scm';
  account: string;
  /** The vendor the account authenticates against, when known. */
  kind: string | null;
  /** The agent's `auth:` (`api-key` / `sso`) on its provider entry and on a
   *  fallback hop on that same provider, else `null`. */
  auth_mode?: string | null;
  /** The agent(s) using it (provider/fallback); empty for scm. */
  agents: string[];
  /** Where the choice came from, e.g. "customer default · locked". */
  source: string;
}

export interface PreviewResponse {
  customer: CustomerRef | null;
  accounts: ManifestEntry[];
  warnings: string[];
  /** Echoed when a non-local host was named. */
  host?: string;
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

export interface ProjectRow {
  ws_id: string;
  name: string;
  path: string;
  repo_remote?: string | null;
  branch?: string | null;
  /** Repository landing-page URL derived from `repo_remote` (github/gitlab
   *  only; absent for an unrecognized host or no remote). */
  repo_home_url?: string | null;
  created_at: string;
  last_run_at?: string | null;
  usage: UsageSummary;
  run_count: number;
  last_active?: string | null;
  /** The project's current customer; `null` = none. ABSENT when the CP can't
   *  say (never read absence as "no customer"). */
  customer?: CustomerRef | null;
}

export interface ProjectDetail {
  project: ProjectRow;
  runs: {
    total: number;
    running: number;
    by_status: Record<string, number>;
    by_surface: { workflow: number; autoflow: number };
  };
  sessions: { total: number; active: number };
  /** Cheap rollup — targets count + findings count only.
   * `assessed_pct` is served lazily by `getProjectAssessedPct`. */
  coverage: { targets: number; findings: number };
  recent_runs: RunListRow[];
  usage: UsageSummary;
}

/** Response from the lazy `GET /api/projects/:wsId/coverage/assessed` endpoint. */
export interface ProjectAssessedPct {
  assessed_pct: number | null;
}

export interface ProjectCoverageRow {
  target_id: string;
  assertion_lines: number;
  has_catalog: boolean;
  findings: number;
}

// ---------------------------------------------------------------------------
// Project code browsing
// ---------------------------------------------------------------------------

export interface TreeEntry {
  name: string;
  path: string;
  kind: 'dir' | 'file';
}
export interface TreeResult {
  path: string;
  parent: string | null;
  entries: TreeEntry[];
}
export interface FileContent {
  available: boolean;
  path?: string;
  language?: string | null;
  totalLines?: number;
  lines?: { n: number; text: string }[];
  reason?: string;
}
/** Mirrors the backend's `GET /api/projects/:ws_id/files` response shape —
 *  a flat, sorted, workspace-relative list of every file in the project
 *  (for project-wide search, vs. `getProjectTree`'s lazy per-dir listing). */
export interface FileListResult {
  files: string[];
  truncated: boolean;
}

// ---------------------------------------------------------------------------
// Source preview
// ---------------------------------------------------------------------------

/** Mirrors the backend's `GET /api/runs/:id/source` response shape. */
export interface SourceSlice {
  available: boolean;
  path?: string;
  language?: string | null;
  startLine?: number;
  endLine?: number;
  targetLine?: number;
  totalLines?: number;
  lines?: { n: number; text: string }[];
  reason?: string;
}

// ---------------------------------------------------------------------------
// AST tree (CST viewer)
// ---------------------------------------------------------------------------

/** Mirrors `rupu_ast::AstNode`'s `camelCase` serde shape. */
export interface AstNode {
  kind: string;
  named: boolean;
  field?: string;
  startLine: number;
  startCol: number;
  endLine: number;
  endCol: number;
  matched: boolean;
  children: AstNode[];
}

/** Mirrors the backend's `GET /api/runs/:id/ast` response shape. */
export interface AstResponse {
  available: boolean;
  language?: string;
  root?: AstNode;
  truncated?: boolean;
  reason?: string;
}

// ---------------------------------------------------------------------------
// List pagination
// ---------------------------------------------------------------------------

export interface ListParams {
  offset?: number;
  limit?: number;
}

/** Params for a call whose request the caller may abandon (the per-host list engine does). */
export interface Cancellable {
  /** Aborts the request (closes the connection) when signalled. */
  signal?: AbortSignal;
}

function pageQuery(params?: ListParams): URLSearchParams {
  const q = new URLSearchParams();
  if (params?.offset != null) q.set('offset', String(params.offset));
  if (params?.limit != null) q.set('limit', String(params.limit));
  return q;
}

// ---------------------------------------------------------------------------
// Shared firehose EventSource
// ---------------------------------------------------------------------------

interface FirehoseSubscriber {
  onEvent: (e: RunEvent) => void;
  onError?: (e: Event) => void;
  onOpen?: () => void;
}

/**
 * The one shared connection behind every parameterless `subscribeEvents`
 * call. Browsers cap concurrent HTTP/1.1 connections per host at ~6, and an
 * SSE stream occupies its slot for as long as it lives — with the shell's
 * live pill, the Events page, and the dashboard each opening their own
 * EventSource (plus per-run streams on run detail), a couple of CP tabs
 * exhaust the pool and the next EventSource sits in CONNECTING forever:
 * no `open`, no frames, no error, while the server is perfectly healthy
 * (reproduced live against `cp serve` 0.75.0-beta.3). Fanning every
 * firehose consumer out from a single refcounted EventSource keeps the
 * page's footprint at one connection no matter how many components listen.
 */
let sharedFirehose: { es: EventSource; subs: Set<FirehoseSubscriber> } | null = null;

function subscribeSharedFirehose(sub: FirehoseSubscriber): () => void {
  if (!sharedFirehose) {
    const es = new EventSource('/api/events/stream');
    const state = { es, subs: new Set<FirehoseSubscriber>() };
    es.onmessage = (m) => {
      const ev = JSON.parse(m.data) as RunEvent;
      state.subs.forEach((s) => s.onEvent(ev));
    };
    es.onerror = (e) => state.subs.forEach((s) => s.onError?.(e));
    es.onopen = () => state.subs.forEach((s) => s.onOpen?.());
    sharedFirehose = state;
  } else if (sharedFirehose.es.readyState === EventSource.OPEN) {
    // Late subscriber to an already-open stream: it still deserves the
    // "connected" signal its own EventSource would have delivered.
    // Deferred so subscribing never re-enters the caller synchronously.
    queueMicrotask(() => {
      if (sharedFirehose?.subs.has(sub)) sub.onOpen?.();
    });
  }
  const state = sharedFirehose;
  state.subs.add(sub);
  return () => {
    state.subs.delete(sub);
    if (sharedFirehose === state && state.subs.size === 0) {
      state.es.close();
      sharedFirehose = null;
    }
  };
}

// ---------------------------------------------------------------------------
// API object
// ---------------------------------------------------------------------------

export const api = {
  // --- Launch preview ---
  /** The customer and the provider / fallback / SCM accounts a launch from
   *  this directory would use. 409 when the launch itself would fail (a
   *  project assigned to a customer that no longer exists). */
  launchPreview(body: PreviewBody, signal?: AbortSignal): Promise<PreviewResponse> {
    return request<PreviewResponse>('/api/launch/preview', {
      method: 'POST',
      body: JSON.stringify(body),
      signal,
    });
  },

  // --- Dashboard ---
  /**
   * `range` selects the trend window; `host` (optional) scopes the fan-out to
   * one registered host id instead of every host — used to paint the local
   * host first and merge remotes in as they answer.
   */
  getDashboard(range: DashboardRange = '30d', host?: string, customer?: CustomerScope): Promise<DashboardResponse> {
    const hostQs = host ? `&host=${encodeURIComponent(host)}` : '';
    const q = new URLSearchParams();
    setCustomer(q, customer);
    const customerQs = q.toString() ? `&${q.toString()}` : '';
    return request<DashboardResponse>(`/api/dashboard?range=${range}${hostQs}${customerQs}`);
  },

  // --- Usage ---
  /**
   * `window` + `pivot` drive the /usage page's attribution view: `pivot`
   * forwards to `group_by` (an unknown value 400s server-side rather than
   * silently defaulting to a model breakdown), and `host` optionally scopes
   * to one registered host — same idiom as `getDashboard`. `window` defaults
   * to the 30-day preset (via `presetWindow`) so existing callers that don't
   * yet track a window keep working.
   */
  getUsage(
    win: UsageWindow = presetWindow('30d'),
    pivot: Pivot = 'model',
    host?: string,
    signal?: AbortSignal,
    customer?: CustomerScope,
  ): Promise<UsageResponse> {
    const q = new URLSearchParams({ since: win.since, until: win.until, group_by: pivot });
    if (host) q.set('host', host);
    setCustomer(q, customer);
    return request<UsageResponse>(`/api/usage?${q.toString()}`, { signal });
  },
  /** Per-bucket usage timeline (chronological). `bucket` defaults to `day`. */
  getUsageTimeline(opts?: {
    since?: string;
    until?: string;
    bucket?: 'day' | 'week';
    customer?: CustomerScope;
  }): Promise<UsageTimelineBucket[]> {
    const q = new URLSearchParams();
    setCustomer(q, opts?.customer);
    if (opts?.since) q.set('since', opts.since);
    if (opts?.until) q.set('until', opts.until);
    if (opts?.bucket) q.set('bucket', opts.bucket);
    const qs = q.toString();
    return request<UsageTimelineBucket[]>(`/api/usage/timeline${qs ? `?${qs}` : ''}`);
  },
  /**
   * Cost outliers — runs far above their workflow's own median. LOCAL-ONLY:
   * `/api/usage/outliers` does not fan out across hosts (see the doc comment
   * on `rupu-cp/src/api/usage_outliers.rs`), so this accepts single-host
   * results and does not take a `host` param.
   */
  getUsageOutliers(
    win: UsageWindow = presetWindow('30d'),
    customer?: CustomerScope,
    onHostsWithoutCustomer?: HostsWithoutCustomerSink,
  ): Promise<OutlierRun[]> {
    const q = new URLSearchParams({ since: win.since, until: win.until });
    setCustomer(q, customer);
    return requestMaybeReportingHosts<OutlierRun[]>(
      `/api/usage/outliers?${q.toString()}`,
      undefined,
      onHostsWithoutCustomer,
    );
  },
  /**
   * Flat per-`(run × model)` usage rows — the finest grain the `/usage`
   * page's interactive graph filters client-side (see `buildTimeline`). Like
   * `getUsageOutliers`, LOCAL-ONLY: `/api/usage/runs` does not fan out across
   * hosts, so this takes no `host` param. `workspaceId` (optional) scopes to
   * one project's runs — what the Projects page's usage tab uses.
   */
  getUsageRuns(
    win: UsageWindow = presetWindow('30d'),
    workspaceId?: string,
    customer?: CustomerScope,
    onHostsWithoutCustomer?: HostsWithoutCustomerSink,
  ): Promise<UsageRunRow[]> {
    const q = new URLSearchParams({ since: win.since, until: win.until });
    if (workspaceId) q.set('workspace_id', workspaceId);
    setCustomer(q, customer);
    return requestMaybeReportingHosts<UsageRunRow[]>(
      `/api/usage/runs?${q.toString()}`,
      undefined,
      onHostsWithoutCustomer,
    );
  },

  // --- Runs ---
  getRuns(
    params?: ListParams & Cancellable & {
      host?: string;
      customer?: CustomerScope;
      onHostsWithoutCustomer?: HostsWithoutCustomerSink;
    },
  ): Promise<RunListRow[]> {
    const q = new URLSearchParams();
    if (params?.offset != null) q.set('offset', String(params.offset));
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.host) q.set('host', params.host);
    setCustomer(q, params?.customer);
    const qs = q.toString();
    return requestMaybeReportingHosts<RunListRow[]>(
      `/api/runs${qs ? `?${qs}` : ''}`,
      { signal: params?.signal },
      params?.onHostsWithoutCustomer,
    );
  },
  getRun(id: string, opts?: { host?: string }): Promise<{ run: RunRecord; steps: StepResultRecord[]; usage: UsageSummary }> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return request<{ run: RunRecord; steps: StepResultRecord[]; usage: UsageSummary }>(
      `/api/runs/${encodeURIComponent(id)}${qs}`,
    );
  },
  getRunGraph(id: string, opts?: { host?: string }): Promise<RunGraphResponse> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return request<RunGraphResponse>(`/api/runs/${encodeURIComponent(id)}/graph${qs}`);
  },
  /**
   * Autoflow-history context for a run, for the Autoflow panel on RunDetail.
   * Returns `null` (never throws) when the run has no autoflow-history trail
   * — a plain, non-autoflow run — which is the caller's signal to render no
   * panel at all.
   */
  async getRunAutoflow(id: string): Promise<AutoflowRunContext | null> {
    try {
      return await request<AutoflowRunContext>(`/api/runs/${encodeURIComponent(id)}/autoflow`);
    } catch (e: unknown) {
      if (e instanceof ApiError && e.status === 404) return null;
      throw e;
    }
  },
  /** Record approval for an awaiting run. The run stays `awaiting_approval`
   *  but gains `resume_requested_at` (+ `resume_mode`); a worker then resumes
   *  it in the chosen permission mode (defaults to `ask`).
   *
   *  `gate` (Task 5b-2b, spec §7) targets a specific parked gate on a run
   *  that has batch-parked more than one (two concurrent DAG paths each
   *  hitting a gate). Omit it for a run with at most one parked gate — the
   *  server-side back-compat contract is identical to before this param
   *  existed. Passing it when there's genuinely only one gate is also safe
   *  (validated against the sole gate, same outcome). */
  async approveRun(
    id: string,
    mode?: 'ask' | 'bypass' | 'readonly',
    host?: string,
    gate?: string,
  ): Promise<void> {
    const body: Record<string, unknown> = {};
    if (mode) body.mode = mode;
    const qsParams: string[] = [];
    if (host) qsParams.push(`host=${encodeURIComponent(host)}`);
    if (gate) qsParams.push(`gate=${encodeURIComponent(gate)}`);
    const qs = qsParams.length ? `?${qsParams.join('&')}` : '';
    await request<{ run: RunRecord; steps: StepResultRecord[]; usage: UsageSummary }>(
      `/api/runs/${encodeURIComponent(id)}/approve${qs}`,
      { method: 'POST', body: Object.keys(body).length ? JSON.stringify(body) : undefined },
    );
  },
  /** Reject an awaiting run (terminal → `rejected`, unless a sibling gate is
   *  still parked — see `gate` below).
   *
   *  `gate` (Task 5b-2b, spec §7) targets a specific parked gate, mirroring
   *  `approveRun`'s `gate` param. */
  async rejectRun(id: string, reason: string, host?: string, gate?: string): Promise<void> {
    const body: Record<string, unknown> = { reason };
    const qsParams: string[] = [];
    if (host) qsParams.push(`host=${encodeURIComponent(host)}`);
    if (gate) qsParams.push(`gate=${encodeURIComponent(gate)}`);
    const qs = qsParams.length ? `?${qsParams.join('&')}` : '';
    await request<{ run: RunRecord; steps: StepResultRecord[]; usage: UsageSummary }>(
      `/api/runs/${encodeURIComponent(id)}/reject${qs}`,
      { method: 'POST', body: JSON.stringify(body) },
    );
  },
  /** Cancel a non-terminal run (terminal → `cancelled`). */
  async cancelRun(id: string, reason?: string, host?: string): Promise<void> {
    const body: Record<string, unknown> = {};
    if (reason) body.reason = reason;
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request<{ run: RunRecord; steps: StepResultRecord[]; usage: UsageSummary }>(
      `/api/runs/${encodeURIComponent(id)}/cancel${qs}`,
      { method: 'POST', body: Object.keys(body).length ? JSON.stringify(body) : undefined },
    );
  },
  /**
   * Pause a running run at its next cooperative checkpoint (stays
   * non-terminal — `status` flips to `"paused"` synchronously on this CP).
   * Throws `ApiError` (409) when the run is not currently `running`.
   */
  async pauseRun(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request<{ run: RunRecord; steps: StepResultRecord[]; usage: UsageSummary }>(
      `/api/runs/${encodeURIComponent(id)}/pause${qs}`,
      { method: 'POST' },
    );
  },
  /**
   * Request resume of a paused run — marker-only (the run stays `paused`
   * until a worker picks it up and emits `run_resumed`/`step_resumed`).
   * Throws `ApiError` (409) when the run isn't `paused`, or (501) when this
   * deploy has no launcher (`rupu cp serve` not running).
   */
  async resumeRun(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request<{ run: RunRecord; steps: StepResultRecord[]; usage: UsageSummary }>(
      `/api/runs/${encodeURIComponent(id)}/resume${qs}`,
      { method: 'POST' },
    );
  },
  /** Archive a terminal run (hides it from the default run list). */
  async archiveRun(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request(`/api/runs/${encodeURIComponent(id)}/archive${qs}`, { method: 'POST' });
  },
  /** Restore a previously-archived run back to the active list. */
  async restoreRun(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request(`/api/runs/${encodeURIComponent(id)}/restore${qs}`, { method: 'POST' });
  },
  /** Permanently delete a run and its on-disk transcripts. */
  async deleteRun(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request(`/api/runs/${encodeURIComponent(id)}${qs}`, { method: 'DELETE' });
  },
  /**
   * Archive a STANDALONE agent-run transcript (row-actions Task 3, backed by
   * Task 2's `POST /api/transcripts/:id/archive`). `id` is the row's
   * `run_id` — pass this only for an `AgentRunRow` with `source ===
   * 'standalone'`; a session-owned transcript refuses with a 409. No
   * `restoreTranscript` counterpart: `rupu transcript restore` doesn't exist.
   *
   * `ignoreLiveness` — the PID-reuse escape hatch (Plan 2). Defaults to
   * `false`/omitted; only pass `true` after the operator has explicitly
   * confirmed the recorded pid was reused by an unrelated process (see
   * `AgentRuns.tsx`'s second-confirm flow) — a still-live run's transcript
   * is genuinely lost if this is wrong.
   */
  async archiveTranscript(id: string, host?: string, ignoreLiveness?: boolean): Promise<void> {
    const params = new URLSearchParams();
    if (host) params.set('host', host);
    if (ignoreLiveness) params.set('ignore_liveness', 'true');
    const qs = params.toString();
    await request(`/api/transcripts/${encodeURIComponent(id)}/archive${qs ? `?${qs}` : ''}`, {
      method: 'POST',
    });
  },
  /** Permanently delete a STANDALONE agent-run transcript (Task 2's `DELETE
   *  /api/transcripts/:id`). See `archiveTranscript`'s doc for `id` and
   *  `ignoreLiveness`. */
  async deleteTranscript(id: string, host?: string, ignoreLiveness?: boolean): Promise<void> {
    const params = new URLSearchParams();
    if (host) params.set('host', host);
    if (ignoreLiveness) params.set('ignore_liveness', 'true');
    const qs = params.toString();
    await request(`/api/transcripts/${encodeURIComponent(id)}${qs ? `?${qs}` : ''}`, {
      method: 'DELETE',
    });
  },
  getRunUsageTimeline(id: string, opts?: { host?: string }): Promise<UsageTimelinePoint[]> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return request<UsageTimelinePoint[]>(`/api/runs/${encodeURIComponent(id)}/usage-timeline${qs}`);
  },
  /**
   * Live usage of one run. Pass `since` + `epoch` (from the previous response)
   * to receive only the new tail of `points`; either alone is ignored.
   */
  getRunUsage(
    id: string,
    opts?: { host?: string; since?: number; epoch?: string },
  ): Promise<RunUsageResponse> {
    const q = new URLSearchParams();
    if (opts?.host) q.set('host', opts.host);
    if (opts?.since != null && opts?.epoch != null) {
      q.set('since', String(opts.since));
      q.set('epoch', opts.epoch);
    }
    const qs = q.toString() ? `?${q}` : '';
    return request<RunUsageResponse>(`/api/runs/${encodeURIComponent(id)}/usage${qs}`);
  },
  /** Every child a LOCAL run launched, in launch order per parent. There is
   *  no `?host=`: the endpoint reads this CP's run store only. */
  async getRunChildren(id: string, signal?: AbortSignal): Promise<RunChild[]> {
    return (await api.getRunChildTree(id, signal)).children;
  },
  /** `getRunChildren` with the walk's `truncated` flag (past the server's
   *  cap the children of the runs it didn't reach are missing). */
  async getRunChildTree(id: string, signal?: AbortSignal): Promise<ChildTree> {
    const res = await request<{ children: RunChild[]; truncated?: boolean }>(
      `/api/runs/${encodeURIComponent(id)}/children`,
      { signal },
    );
    return { children: res.children, truncated: res.truncated === true };
  },
  /** Every child under a LOCAL agentiflow: the units its lead launched and,
   *  under each unit that is a `rupu run`, that run's own launch tree. Same
   *  shape as `getRunChildren`; no `?host=`. */
  async getAgentiflowChildren(id: string, signal?: AbortSignal): Promise<RunChild[]> {
    return (await api.getAgentiflowChildTree(id, signal)).children;
  },
  /** `getAgentiflowChildren` with the walk's `truncated` flag: past its cap
   *  (2000 run directories) the children of the runs it didn't reach are
   *  missing, and a view drawing the tree says so. */
  async getAgentiflowChildTree(id: string, signal?: AbortSignal): Promise<ChildTree> {
    const res = await request<{ children: RunChild[]; truncated?: boolean }>(
      `/api/agentiflows/${encodeURIComponent(id)}/children`,
      { signal },
    );
    return { children: res.children, truncated: res.truncated === true };
  },
  /** A LOCAL agentiflow's board: claims and directives. 501 = unavailable. */
  getAgentiflowBoard(id: string, opts?: Cancellable): Promise<BoardResult> {
    return orBoardUnavailable(
      request<BoardView>(`/api/agentiflows/${encodeURIComponent(id)}/board`, { signal: opts?.signal }).then(
        (board) => ({ kind: 'ok' as const, board }),
      ),
    );
  },
  /** A run's board, here or on `host`; a host that can't serve it is `unavailable`. */
  getRunBoard(id: string, opts?: { host?: string } & Cancellable): Promise<BoardResult> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return orBoardUnavailable(
      request<BoardView>(`/api/runs/${encodeURIComponent(id)}/board${qs}`, { signal: opts?.signal }).then(
        (board) => ({ kind: 'ok' as const, board }),
      ),
    );
  },
  /** The YAML of a workflow the agentiflow's lead generated (404 if `handle` isn't one). */
  getAgentiflowGenerated(id: string, handle: string, opts?: Cancellable): Promise<GeneratedDefinition> {
    return request<GeneratedDefinition>(
      `/api/agentiflows/${encodeURIComponent(id)}/generated/${encodeURIComponent(handle)}`,
      { signal: opts?.signal },
    );
  },
  /** One unit's final answer, fetched on demand — the units list omits it
   *  (it can be multi-KB / a whole transcript read). `null` = no answer. */
  async getAgentiflowUnitOutput(id: string, unitId: string, signal?: AbortSignal): Promise<string | null> {
    const res = await request<{ output: string | null }>(
      `/api/agentiflows/${encodeURIComponent(id)}/units/${encodeURIComponent(unitId)}/output`,
      { signal },
    );
    return res.output;
  },
  getSessionUsageTimeline(id: string, opts?: { host?: string }): Promise<UsageTimelinePoint[]> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return request<UsageTimelinePoint[]>(`/api/sessions/${encodeURIComponent(id)}/usage-timeline${qs}`);
  },
  /** Turn-runs of a session, oldest-first — one row per `send` (chat turn). */
  getSessionRuns(id: string, opts?: { host?: string }): Promise<SessionRunRow[]> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return request<SessionRunRow[]>(`/api/sessions/${encodeURIComponent(id)}/runs${qs}`);
  },
  getWorkflowRuns(
    params?: ListParams & Cancellable & ListQueryOpts & { host?: string; customer?: CustomerScope },
  ): Promise<RunListRow[]> {
    const q = new URLSearchParams();
    if (params?.offset != null) q.set('offset', String(params.offset));
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.host) q.set('host', params.host);
    setCustomer(q, params?.customer);
    return requestList<RunListRow>('/api/runs/workflows', q, params ?? {});
  },
  getAutoflowRuns(params?: ListParams & Cancellable & { host?: string }): Promise<AutoflowCycleRow[]> {
    const q = new URLSearchParams();
    if (params?.offset != null) q.set('offset', String(params.offset));
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.host) q.set('host', params.host);
    const qs = q.toString();
    return request<AutoflowCycleRow[]>(`/api/runs/autoflows${qs ? `?${qs}` : ''}`, { signal: params?.signal });
  },
  getAutoflowEvents(params?: ListParams & Cancellable & { host?: string }): Promise<AutoflowEventRow[]> {
    const q = new URLSearchParams();
    if (params?.offset != null) q.set('offset', String(params.offset));
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.host) q.set('host', params.host);
    const qs = q.toString();
    return request<AutoflowEventRow[]>(`/api/runs/autoflows/events${qs ? `?${qs}` : ''}`, { signal: params?.signal });
  },
  /** Autoflow runs plus failed attempts, newest first (`GET /api/runs/autoflows/runs`):
   *  `getWorkflowRuns`'s calling convention (`q`, facets, the left-out-host
   *  headers) over the autoflow registry (`AUTOFLOW_RUN_FIELDS`). */
  getAutoflowRunList(
    params?: ListParams & Cancellable & ListQueryOpts & { host?: string; customer?: CustomerScope },
  ): Promise<AutoflowRunRow[]> {
    const q = new URLSearchParams();
    if (params?.offset != null) q.set('offset', String(params.offset));
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.host) q.set('host', params.host);
    setCustomer(q, params?.customer);
    return requestList<AutoflowRunRow>('/api/runs/autoflows/runs', q, params ?? {});
  },
  /** Recent autoflow failures that name no workflow, grouped by host and
   *  subject (`GET /api/runs/autoflows/problems`). */
  getAutoflowProblems(params?: Cancellable & { host?: string }): Promise<AutoflowProblem[]> {
    const q = new URLSearchParams();
    if (params?.host) q.set('host', params.host);
    const qs = q.toString();
    return request<AutoflowProblem[]>(`/api/runs/autoflows/problems${qs ? `?${qs}` : ''}`, { signal: params?.signal });
  },
  /** Agentiflow runs (local only), newest first. */
  async getAgentiflows(opts?: Cancellable): Promise<AgentiflowRow[]> {
    const res = await request<{ rows: AgentiflowRow[] }>('/api/agentiflows', { signal: opts?.signal });
    return res.rows;
  },
  /** One agentiflow run: record, definition snapshot, events, units, lead transcripts. */
  getAgentiflow(id: string, opts?: Cancellable): Promise<AgentiflowDetail> {
    return request<AgentiflowDetail>(`/api/agentiflows/${encodeURIComponent(id)}`, { signal: opts?.signal });
  },

  /** A run's, session's or agentiflow's message space, here or on `host`.
   *  A host that can't serve it (501) is `unavailable`, with the reason. */
  getMessages(
    route: MessageRoute,
    id: string,
    opts?: { host?: string; after?: string; limit?: number; kinds?: MessageKind[] } & Cancellable,
  ): Promise<MessagesResult> {
    const q = new URLSearchParams();
    if (opts?.host) q.set('host', opts.host);
    if (opts?.after) q.set('after', opts.after);
    if (opts?.limit != null) q.set('limit', String(opts.limit));
    if (opts?.kinds?.length) q.set('kind', opts.kinds.join(','));
    const qs = q.toString();
    return orUnavailable(
      request<MessagesView>(`${messagesPath(route, id)}${qs ? `?${qs}` : ''}`, { signal: opts?.signal }).then(
        (view) => ({ kind: 'ok' as const, view }),
      ),
    );
  },

  /** Send into a message space as its operator (202). `to` defaults to an
   *  agentiflow's lead, everyone elsewhere. Throws `ApiError` 409 when the
   *  run isn't running, 400 for a bad address or an empty body; a 501 (no
   *  `rupu cp serve`, or a host that can't take messages) is `unavailable`. */
  sendMessage(
    route: MessageRoute,
    id: string,
    body: { to?: string; body: string; urgent?: boolean },
    opts?: { host?: string },
  ): Promise<MessageSendResult> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return orUnavailable(
      request<OperatorSendReply>(`${messagesPath(route, id)}${qs}`, {
        method: 'POST',
        body: JSON.stringify(body),
      }).then((reply) => ({ kind: 'sent' as const, reply })),
    );
  },

  /** Follow a space's log on this host (remote hosts are polled with
   *  `getMessages`): every line from the start, then each as it is
   *  appended. The browser reconnects with `Last-Event-ID` (a line number),
   *  so a reconnect resumes rather than replays. */
  subscribeMessages(
    route: MessageRoute,
    id: string,
    handlers: { onFrame: (f: MessageStreamFrame) => void; onOpen?: () => void; onError?: (e: Event) => void },
  ): () => void {
    const es = new EventSource(`${messagesPath(route, id)}/stream`);
    es.onmessage = (m) => handlers.onFrame(JSON.parse(m.data) as MessageStreamFrame);
    if (handlers.onOpen) es.onopen = handlers.onOpen;
    if (handlers.onError) es.onerror = handlers.onError;
    return () => es.close();
  },

  /** The engagement's granular event feed: the coordinator lifecycle merged with
   *  per-unit lifecycle (`af_unit_started` / `af_unit_completed`), oldest first.
   *  Rendered through the shared RunEventFeed / EventCard. */
  /** Tokens per model call across the lead and every unit, in call order,
   *  labelled by lead round (`round N`). Local only. */
  getAgentiflowUsageTimeline(id: string, opts?: Cancellable): Promise<UsageTimelinePoint[]> {
    return request<UsageTimelinePoint[]>(`/api/agentiflows/${encodeURIComponent(id)}/usage-timeline`, {
      signal: opts?.signal,
    });
  },
  getAgentiflowEvents(id: string, opts?: Cancellable): Promise<{ events: AgentiflowEvent[] }> {
    return request<{ events: AgentiflowEvent[] }>(`/api/agentiflows/${encodeURIComponent(id)}/events`, { signal: opts?.signal });
  },

  /** Engagement assets (hosts/services/sites/routes/files). Optionally scoped
   *  to one workspace / coverage target. */
  async getAssets(opts?: { ws_id?: string; target?: string } & Cancellable): Promise<AssetRow[]> {
    const q = new URLSearchParams();
    if (opts?.ws_id) q.set('ws_id', opts.ws_id);
    if (opts?.target) q.set('target', opts.target);
    const qs = q.toString();
    const res = await request<{ assets: AssetRow[] }>(`/api/assets${qs ? `?${qs}` : ''}`, { signal: opts?.signal });
    return res.assets;
  },
  /** Active autoflow claims — leased issues the worker is (or was) driving. */
  getAutoflowClaims(): Promise<AutoflowClaim[]> {
    return request<AutoflowClaim[]>('/api/autoflows/claims');
  },
  /** Release a claim — frees the issue for re-claim on the next cycle. */
  releaseClaim(issueRef: string): Promise<{ released: boolean }> {
    return request<{ released: boolean }>('/api/autoflows/claims/release', {
      method: 'POST',
      body: JSON.stringify({ issue_ref: issueRef }),
    });
  },
  /** Requeue a claim — wakes the autoflow worker to re-drive the issue now. */
  requeueClaim(issueRef: string): Promise<{ wake_id: string }> {
    return request<{ wake_id: string }>('/api/autoflows/claims/requeue', {
      method: 'POST',
      body: JSON.stringify({ issue_ref: issueRef }),
    });
  },
  getAgentRuns(
    params?: ListParams & Cancellable & ListQueryOpts & { host?: string; customer?: CustomerScope },
  ): Promise<AgentRunRow[]> {
    const q = new URLSearchParams();
    if (params?.offset != null) q.set('offset', String(params.offset));
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.host) q.set('host', params.host);
    setCustomer(q, params?.customer);
    return requestList<AgentRunRow>('/api/runs/agents', q, params ?? {});
  },
  getAutoflowDefs(): Promise<AutoflowDefRow[]> {
    return request<AutoflowDefRow[]>('/api/autoflows');
  },

  // --- Skills ---
  /** Installed skills: the global layer, plus `wsId`'s project layer. A layer
   * the server could not read is left out of `skills` and named in `warnings`. */
  async getSkillsListing(wsId?: string): Promise<SkillsListing> {
    const res = await request<{ skills: SkillRow[]; warnings?: string[] }>(`/api/skills${wsQuery(wsId, '?')}`);
    return { skills: res.skills, warnings: res.warnings ?? [] };
  },
  /** The rows of `getSkillsListing`, for the skill pickers. */
  async getSkills(wsId?: string): Promise<SkillRow[]> {
    return (await api.getSkillsListing(wsId)).skills;
  },
  /** One installed skill. A project-layer skill needs its project's `wsId`. */
  getSkill(layer: SkillLayer, name: string, wsId?: string): Promise<SkillDetail> {
    return request<SkillDetail>(
      `/api/skills/${encodeURIComponent(layer)}/${encodeURIComponent(name)}${wsQuery(wsId, '?')}`,
    );
  },

  // --- Tools (MCP catalog) ---
  async getTools(): Promise<ToolSpec[]> {
    const res = await request<{ tools: ToolSpec[] }>('/api/tools');
    return res.tools;
  },
  /**
   * Enable or disable an autoflow — writes `autoflow.enabled` to the on-disk
   * workflow YAML. Throws `ApiError` (501) when this deploy has no launcher
   * (`rupu cp serve` not running), (404) when `name` doesn't resolve to a
   * known autoflow — including a 404 when `target` is given but doesn't
   * match any row (the server never falls back to a different layer once an
   * explicit scope is requested). Resolves to the updated `{ name, enabled }`
   * state.
   *
   * `target` (build via `scopeSelectorFor(row)`) pins the request to the
   * EXACT row's file — required to disambiguate a name shared by two
   * different repos (see `ScopeSelector`'s doc comment); omit it only for
   * back-compat call sites that still want the server's implicit
   * (project-first) resolution.
   */
  setAutoflowEnabled(
    name: string,
    enabled: boolean,
    target?: ScopeSelector,
  ): Promise<SetAutoflowEnabledResponse> {
    return request<SetAutoflowEnabledResponse>(
      `/api/autoflows/${encodeURIComponent(name)}/${enabled ? 'enable' : 'disable'}${scopeQueryString(target)}`,
      { method: 'POST' },
    );
  },

  // --- Agents ---
  getAgents(): Promise<AgentSummary[]> {
    return request<AgentSummary[]>('/api/agents');
  },
  getAgent(name: string): Promise<AgentDetail> {
    return request<AgentDetail>(`/api/agents/${encodeURIComponent(name)}`);
  },
  launchAgent(
    agent: string,
    opts: { prompt?: string; mode?: LaunchMode; target?: string; working_dir?: string; host?: string } & SkillEntries = {},
  ): Promise<LaunchResult> {
    return request<LaunchResult>(`/api/agents/${encodeURIComponent(agent)}/run`, {
      method: 'POST',
      body: JSON.stringify({ prompt: opts.prompt, mode: opts.mode, target: opts.target, working_dir: opts.working_dir, host: opts.host, ...skillKeys(opts) }),
    });
  },
  startSession(
    agent: string,
    opts: { prompt?: string; mode?: LaunchMode; target?: string; working_dir?: string; host?: string } & SkillEntries = {},
  ): Promise<{ session_id: string }> {
    return request<{ session_id: string }>(`/api/agents/${encodeURIComponent(agent)}/session`, {
      method: 'POST',
      body: JSON.stringify({ prompt: opts.prompt, mode: opts.mode, target: opts.target, working_dir: opts.working_dir, host: opts.host, ...skillKeys(opts) }),
    });
  },
  /**
   * Overwrite an agent's `.md` definition. The body is validated + reloaded
   * server-side; nothing is written on error. Throws `ApiError` with the parse
   * error message (400) — including when the frontmatter `name` mismatches the
   * route — and resolves to the reloaded `AgentDetail` on success.
   *
   * `target` (build via `scopeSelectorFor(agent)`) pins the write to the
   * EXACT row's file — the SAME shape `deleteAgent` takes — so saving a
   * project-scoped agent edits the project file, never a same-named global
   * file it shadows. Omit only for back-compat callers that want the
   * server's implicit (project-first) resolution; 404 if `target` is given
   * and doesn't match (no fallback to another layer once a scope is
   * explicitly requested).
   */
  saveAgent(name: string, raw: string, target?: ScopeSelector): Promise<AgentDetail> {
    return request<AgentDetail>(`/api/agents/${encodeURIComponent(name)}${scopeQueryString(target)}`, {
      method: 'PUT',
      body: JSON.stringify({ raw }),
    });
  },
  /**
   * Create a new agent from a raw `.md` definition. 409 if the agent already
   * exists, 400 on parse error. Resolves to the reloaded `AgentDetail`.
   */
  createAgent(raw: string): Promise<AgentDetail> {
    return request<AgentDetail>('/api/agents', {
      method: 'POST',
      body: JSON.stringify({ raw }),
    });
  },
  /** Delete an agent definition — by `slug` (file stem), not frontmatter
   *  `name`; see `AgentSummary.slug`'s doc comment. Resolves project-aware
   *  (project-first, then global — same precedence `getAgent` uses), so this
   *  is safe to call for any row regardless of scope. 404 if absent, or if
   *  `target` is given and doesn't match (no fallback to another layer once
   *  a scope is explicitly requested).
   *
   *  `target` (build via `scopeSelectorFor(agent)`) pins the request to the
   *  EXACT row's file — required to disambiguate a slug shared by two
   *  different repos; omit it only for back-compat callers that want the
   *  server's implicit (project-first) resolution. Returns the resolved
   *  `scope`/`scope_kind` so the caller can confirm which layer's file was
   *  ACTUALLY removed rather than assuming it matched what was shown. */
  async deleteAgent(name: string, target?: ScopeSelector): Promise<DeleteResult> {
    return request<DeleteResult>(
      `/api/agents/${encodeURIComponent(name)}${scopeQueryString(target)}`,
      { method: 'DELETE' },
    );
  },

  // --- Workflows ---
  getWorkflows(): Promise<WorkflowSummary[]> {
    return request<WorkflowSummary[]>('/api/workflows');
  },
  getWorkflow(name: string): Promise<WorkflowDetail> {
    return request<WorkflowDetail>(`/api/workflows/${encodeURIComponent(name)}`);
  },
  /**
   * Overwrite a workflow's `.yaml` definition. The body is validated + reloaded
   * server-side; nothing is written on error. Throws `ApiError` with the parse
   * error message (400) — including when the parsed `name` mismatches the route
   * — and resolves to the reloaded `WorkflowDetail` on success.
   *
   * `target` (build via `scopeSelectorFor(workflow)`) pins the write to the
   * EXACT row's file — the SAME shape `deleteWorkflow` takes — so saving a
   * project-scoped workflow edits the project file, never a same-named
   * global file it shadows. Omit only for back-compat callers that want the
   * server's implicit (project-first) resolution; 404 if `target` is given
   * and doesn't match (no fallback to another layer once a scope is
   * explicitly requested).
   */
  saveWorkflow(name: string, raw: string, target?: ScopeSelector): Promise<WorkflowDetail> {
    return request<WorkflowDetail>(`/api/workflows/${encodeURIComponent(name)}${scopeQueryString(target)}`, {
      method: 'PUT',
      body: JSON.stringify({ raw }),
    });
  },
  /**
   * Create a new workflow from a raw `.yaml` definition. 409 if a workflow with
   * the parsed `name` already exists, 400 on parse error. Resolves to the
   * reloaded `WorkflowDetail`.
   */
  createWorkflow(raw: string): Promise<WorkflowDetail> {
    return request<WorkflowDetail>('/api/workflows', {
      method: 'POST',
      body: JSON.stringify({ raw }),
    });
  },
  /** Draft an agent definition from a description. 501 when `rupu cp serve` is not running. */
  generateAgent(body: GenerateBody): Promise<GeneratedDef> {
    return request<GeneratedDef>('/api/agents/generate', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },
  /** Draft a workflow definition from a description. 501 when `rupu cp serve` is not running. */
  generateWorkflow(body: GenerateBody): Promise<GeneratedDef> {
    return request<GeneratedDef>('/api/workflows/generate', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },
  /** Providers/models available for AI generation (empty when unavailable). */
  generateModels(): Promise<ProviderModels[]> {
    return request<ProviderModels[]>('/api/generate/models');
  },
  /** Delete a workflow definition. Resolves project-aware (project-first,
   *  then global — same precedence `getWorkflow` uses), so this is safe to
   *  call for any row regardless of scope. 404 if absent, or if `target` is
   *  given and doesn't match (no fallback to another layer once a scope is
   *  explicitly requested).
   *
   *  `target` (build via `scopeSelectorFor(workflow)`) pins the request to
   *  the EXACT row's file — required to disambiguate a name shared by two
   *  different repos; omit it only for back-compat callers that want the
   *  server's implicit (project-first) resolution. Returns the resolved
   *  `scope`/`scope_kind` so the caller can confirm which layer's file was
   *  ACTUALLY removed rather than assuming it matched what was shown. */
  async deleteWorkflow(name: string, target?: ScopeSelector): Promise<DeleteResult> {
    return request<DeleteResult>(
      `/api/workflows/${encodeURIComponent(name)}${scopeQueryString(target)}`,
      { method: 'DELETE' },
    );
  },
  /** Parse-check a workflow YAML server-side (writes nothing). Resolves
   *  {ok:true} on 200, or {ok:false, error} when the server returns 400. */
  async validateWorkflow(raw: string): Promise<{ ok: boolean; error?: string }> {
    try {
      await request<{ ok: boolean }>('/api/workflows/validate', {
        method: 'POST',
        body: JSON.stringify({ raw }),
      });
      return { ok: true };
    } catch (e) {
      if (e instanceof ApiError) return { ok: false, error: e.message };
      throw e;
    }
  },
  /**
   * Launch a fresh run of `workflow` via the configured launcher.
   * All options are optional — a bare call launches with no inputs in the
   * deployment's default mode. Resolves to the new run id; the run record
   * (and SSE) appears shortly after as the spawned child writes `run.json`.
   */
  launchRun(
    workflow: string,
    opts: { inputs?: Record<string, string>; mode?: LaunchMode; target?: string; working_dir?: string; host?: string } = {},
  ): Promise<LaunchResult> {
    return request<LaunchResult>(`/api/workflows/${encodeURIComponent(workflow)}/run`, {
      method: 'POST',
      body: JSON.stringify({ inputs: opts.inputs, mode: opts.mode, target: opts.target, working_dir: opts.working_dir, host: opts.host }),
    });
  },

  browseDir(path?: string): Promise<BrowseResult> {
    const qs = path ? `?path=${encodeURIComponent(path)}` : '';
    return request<BrowseResult>(`/api/fs/browse${qs}`);
  },

  // --- Sessions ---
  getSessions(
    params?: ListParams & Cancellable & ListQueryOpts & { host?: string; customer?: CustomerScope },
  ): Promise<SessionSummary[]> {
    const q = new URLSearchParams();
    if (params?.offset != null) q.set('offset', String(params.offset));
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.host) q.set('host', params.host);
    setCustomer(q, params?.customer);
    return requestList<SessionSummary>('/api/sessions', q, params ?? {});
  },
  getSession(id: string, opts?: { host?: string }): Promise<SessionSummary> {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    return request<SessionSummary>(`/api/sessions/${encodeURIComponent(id)}${qs}`);
  },
  /**
   * Send a message into a live session. Fire-and-forget — the session's worker
   * processes the turn asynchronously and a fresh run appears in the session's
   * turn-runs list shortly after. Resolves to the new run id.
   * `skills` invokes skills for this turn; the prompt may then be empty.
   * Errors: 400 (neither prompt nor skill, or a malformed skill entry) · 404
   * (no such session) · 409 (session stopped) · 501 (read-only deploy, or a
   * remote host that predates `session.skills`).
   */
  sendSessionMessage(id: string, prompt: string, host?: string): Promise<{ run_id: string }> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    return request<{ run_id: string }>(`/api/sessions/${encodeURIComponent(id)}/send${qs}`, {
      method: 'POST',
      body: JSON.stringify({ prompt }),
    });
  },
  /** Archive an active session (hides it from the active list). */
  async archiveSession(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request(`/api/sessions/${encodeURIComponent(id)}/archive${qs}`, { method: 'POST' });
  },
  /** Restore a previously-archived session back to the active list. */
  async restoreSession(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request(`/api/sessions/${encodeURIComponent(id)}/restore${qs}`, { method: 'POST' });
  },
  /** Permanently delete a session and its on-disk data. */
  async deleteSession(id: string, host?: string): Promise<void> {
    const qs = host ? `?host=${encodeURIComponent(host)}` : '';
    await request(`/api/sessions/${encodeURIComponent(id)}${qs}`, { method: 'DELETE' });
  },

  // --- Workers ---
  getWorkers(): Promise<WorkerView[]> {
    return request<WorkerView[]>('/api/workers');
  },

  // --- Hosts ---
  /** List all registered hosts, each enriched with live health data. */
  getHosts(): Promise<HostView[]> {
    return request<HostView[]>('/api/hosts');
  },
  /**
   * Probe-free host list — `id` / `name` / `transport_kind` only, no
   * `info()` / `active_run_count()` round-trip. Returns promptly even when
   * every registered remote is unreachable; the dashboard uses this to know
   * which hosts to fan `getDashboard(range, hostId)` out to.
   */
  getRegisteredHosts(): Promise<RegisteredHostView[]> {
    return request<RegisteredHostView[]>('/api/hosts/registered');
  },
  /** Register a new remote host. Requires `rupu cp serve` (501 if absent). */
  addHost(body: { name: string; base_url: string; token?: string }): Promise<HostView> {
    return request<HostView>('/api/hosts', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },
  /** Remove a registered host. 400 if `id` is `"local"`. */
  async removeHost(id: string): Promise<void> {
    await request<void>(`/api/hosts/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },
  /**
   * Enroll a new tunnel node.  Returns the new host view, the runnable command
   * (with the CP's WSS URL), and the **one-time** plaintext token.  The token
   * is only present in this response — the server never returns it again.
   * Requires `rupu cp serve` (501 if absent).
   */
  enrollNode(body: { name: string }): Promise<{ host: HostView; command: string; token: string }> {
    return request<{ host: HostView; command: string; token: string }>('/api/hosts/node', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },
  /** Register a new SSH host. `port` and `identity_file` are optional. */
  addSshHost(body: {
    name: string;
    host: string;
    port?: number;
    identity_file?: string;
  }): Promise<HostView> {
    return request<HostView>('/api/hosts/ssh', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },
  /** Register a new bucket (dead-drop) host. `prefix` is optional. */
  addBucketHost(body: {
    name: string;
    url: string;
    prefix?: string;
  }): Promise<HostView> {
    return request<HostView>('/api/hosts/bucket', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },

  // --- Coverage ---
  getCoverage(): Promise<CoverageSummary[]> {
    return request<CoverageSummary[]>('/api/coverage');
  },
  getCoverageDetail(target: string, wsId?: string): Promise<CoverageDetail> {
    const qs = wsId ? `?ws_id=${encodeURIComponent(wsId)}` : '';
    return request<CoverageDetail>(`/api/coverage/${encodeURIComponent(target)}${qs}`);
  },
  getCoverageTemplates(): Promise<TemplateSummary[]> {
    return request<TemplateSummary[]>('/api/coverage/templates');
  },
  getCoverageTemplate(name: string): Promise<TemplateDetail> {
    return request<TemplateDetail>(`/api/coverage/templates/${encodeURIComponent(name)}`);
  },
  getCoverageCatalog(target: string, wsId?: string): Promise<FlatCatalog> {
    const qs = wsId ? `?ws_id=${encodeURIComponent(wsId)}` : '';
    return request<FlatCatalog>(`/api/coverage/${encodeURIComponent(target)}/catalog${qs}`);
  },
  getCoverageAudit(target: string, wsId?: string): Promise<AuditReport> {
    const qs = wsId ? `?ws_id=${encodeURIComponent(wsId)}` : '';
    return request<AuditReport>(`/api/coverage/${encodeURIComponent(target)}/audit${qs}`);
  },
  getCoverageRuns(target: string, wsId?: string): Promise<RunListEntry[]> {
    const qs = wsId ? `?ws_id=${encodeURIComponent(wsId)}` : '';
    return request<RunListEntry[]>(`/api/coverage/${encodeURIComponent(target)}/runs${qs}`);
  },
  getCoverageDiff(
    target: string,
    opts?: { wsId?: string; base?: string; compare?: string },
  ): Promise<RunDiff> {
    const p = new URLSearchParams();
    if (opts?.wsId) p.set('ws_id', opts.wsId);
    if (opts?.base) p.set('base', opts.base);
    if (opts?.compare) p.set('compare', opts.compare);
    const qs = p.toString() ? `?${p.toString()}` : '';
    return request<RunDiff>(`/api/coverage/${encodeURIComponent(target)}/diff${qs}`);
  },

  // --- Findings ---
  getFindings(opts?: {
    wsId?: string;
    workflow?: string;
    runId?: string;
    customer?: CustomerScope;
    q?: string;
  }): Promise<FindingsResponse> {
    const q = new URLSearchParams();
    setCustomer(q, opts?.customer);
    if (opts?.wsId) q.set('ws_id', opts.wsId);
    if (opts?.workflow) q.set('workflow', opts.workflow);
    if (opts?.runId) q.set('run_id', opts.runId);
    if (opts?.q) q.set('q', opts.q);
    const qs = q.toString();
    return request<FindingsResponse>(`/api/findings${qs ? `?${qs}` : ''}`);
  },
  /** `wsId` picks the workspace when the id exists in several (the CP
   *  answers 409 for an ambiguous id without it). */
  getFinding(id: string, wsId?: string | null): Promise<FindingDetail> {
    return request<FindingDetail>(`/api/findings/${encodeURIComponent(id)}${wsQuery(wsId, '?')}`);
  },
  /** Tag findings named by `(ws_id, id)`: finding ids repeat across
   *  workspaces, so the change lands only on the findings meant. */
  tagFindings(findings: FindingTarget[], change: { add?: string[]; remove?: string[] }): Promise<TagAcrossResult> {
    return request<TagAcrossResult>('/api/findings/tags', {
      method: 'POST',
      body: JSON.stringify({
        findings: findings.map((f) => ({ ws_id: f.ws_id, id: f.id })),
        add: change.add ?? [],
        remove: change.remove ?? [],
      }),
    });
  },
  getTagsInUse(opts?: { wsId?: string }): Promise<TagCount[]> {
    const qs = opts?.wsId ? `?ws_id=${encodeURIComponent(opts.wsId)}` : '';
    return request<TagCount[]>(`/api/findings/tags${qs}`);
  },
  /**
   * Render a project report over the findings `body` selects
   * (`POST /api/findings/export`) and return the bytes: one file, or with
   * `split` a zip. The response is binary, so this cannot go through
   * `request<T>` (which parses JSON). When the server names the download
   * (`Content-Disposition`) the Blob comes back as a `File` carrying that
   * name; `File` is a `Blob`, so callers that only want the bytes are
   * unaffected. Errors are `ApiError`s — use `apiErrorMessage` to show them.
   * `opts.signal` aborts the request (the promise rejects with an
   * `AbortError`).
   */
  async exportFindings(body: FindingsExportBody, opts?: { signal?: AbortSignal }): Promise<Blob> {
    const res = await fetch('/api/findings/export', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal: opts?.signal,
    });
    return exportBlob(res);
  },
  /**
   * One finding's report in `format` (`GET /api/findings/:id/export`), as the
   * same server-named `File`-or-`Blob` that `exportFindings` returns. A non-2xx
   * (404 unknown finding, 501 no PDF support) throws an `ApiError` rather than
   * handing back the JSON error as if it were the report.
   */
  async downloadFindingExport(
    id: string,
    format: FindingExportFormat,
    opts?: { signal?: AbortSignal; wsId?: string | null },
  ): Promise<Blob> {
    const res = await fetch(findingExportUrl(id, format, opts?.wsId), {
      credentials: 'same-origin',
      signal: opts?.signal,
    });
    return exportBlob(res);
  },

  /**
   * Subscribe to the JSONL event stream for a single run.
   * The backend sends unnamed SSE data events → arrives on `es.onmessage`.
   *
   * @returns Unsubscribe function — call it to close the EventSource.
   */
  subscribeRunLog(
    id: string,
    onEvent: (e: RunEvent) => void,
    onError?: (e: Event) => void,
    opts?: { host?: string },
  ): () => void {
    const qs = opts?.host ? `?host=${encodeURIComponent(opts.host)}` : '';
    const es = new EventSource(`/api/runs/${encodeURIComponent(id)}/log${qs}`);
    es.onmessage = (m) => onEvent(JSON.parse(m.data) as RunEvent);
    recheckAfterEnd(es, onError);
    return () => es.close();
  },

  /**
   * A local run's events so far, read once from its log stream: the stream
   * replays the whole log first, so it is closed once it has been quiet for
   * `quietMs` after opening (or its last frame), when it ends, or after
   * `maxMs`. Holds no connection after it resolves — for a view that follows
   * the run through the shared firehose instead of a stream of its own.
   * Rejects only when the stream fails before delivering anything.
   */
  readRunLog(id: string, opts?: { quietMs?: number; maxMs?: number; signal?: AbortSignal }): Promise<RunEvent[]> {
    const quietMs = opts?.quietMs ?? 400;
    const maxMs = opts?.maxMs ?? 10_000;
    return new Promise((resolve, reject) => {
      const events: RunEvent[] = [];
      const es = new EventSource(`/api/runs/${encodeURIComponent(id)}/log`);
      let quiet: ReturnType<typeof setTimeout> | null = null;
      const cap = setTimeout(() => done(), maxMs);
      const close = () => {
        es.close();
        if (quiet) clearTimeout(quiet);
        clearTimeout(cap);
        opts?.signal?.removeEventListener('abort', onAbort);
      };
      const done = () => {
        close();
        resolve(events);
      };
      const onAbort = () => {
        close();
        reject(new DOMException('aborted', 'AbortError'));
      };
      const settle = () => {
        if (quiet) clearTimeout(quiet);
        quiet = setTimeout(done, quietMs);
      };
      opts?.signal?.addEventListener('abort', onAbort);
      es.onopen = settle;
      es.onmessage = (m) => {
        events.push(JSON.parse(m.data) as RunEvent);
        settle();
      };
      es.addEventListener('end', done);
      es.onerror = () => {
        if (events.length > 0) done();
        else {
          close();
          reject(new Error(`couldn't read run ${id}'s events`));
        }
      };
    });
  },

  /**
   * "Load history" counterpart to `subscribeEvents` — recent events
   * aggregated from recent runs' `events.jsonl`, newest-first. This is what
   * makes the Live Events page non-empty on load, before any live SSE frame
   * has arrived. Pass `beforeTs`/`beforeRunId`/`beforePos` (a row's
   * `ts`/`run_id`/`pos`) to page backward through older history; omitting
   * them returns the most recent page.
   *
   * All three cursor fields should be passed together (they're the
   * `(ts, run_id, pos)` of the oldest row already loaded) — `ts` alone
   * degrades to a strictly-less-than-`ts` filter that under-returns when
   * many events share one run's fallback `ts` (see `EventsCursor` in
   * `crates/rupu-cp/src/api/events.rs`); `run_id` + `pos` disambiguate
   * those ties so no event is permanently skipped. `query` filters the
   * history on the server (`?q=`, `lib/query/lists/events.ts`' fields).
   */
  getEvents(
    limit?: number,
    beforeTs?: number,
    beforeRunId?: string,
    beforePos?: number,
    query?: string,
  ): Promise<TimedRunEvent[]> {
    const q = new URLSearchParams();
    if (limit != null) q.set('limit', String(limit));
    if (query?.trim()) q.set('q', query);
    if (beforeTs != null) q.set('before_ts', String(beforeTs));
    if (beforeRunId != null) q.set('before_run', beforeRunId);
    if (beforePos != null) q.set('before_pos', String(beforePos));
    const qs = q.toString();
    return request<TimedRunEvent[]>(`/api/events${qs ? `?${qs}` : ''}`);
  },

  /**
   * Subscribe to the global events stream, optionally filtered by run id.
   * The backend sends unnamed SSE data events → arrives on `es.onmessage`.
   *
   * The parameterless (no `run`/`host`) form — the firehose — is served by
   * ONE shared, refcounted EventSource for the whole page, however many
   * components subscribe: see `subscribeSharedFirehose` for why (browser
   * per-host connection caps starve extra SSE connections silently).
   * Filtered forms still get their own dedicated connection.
   *
   * `onOpen` fires when the underlying stream connects (and again after
   * each successful auto-reconnect) — the honest "connected" signal, since
   * a healthy-but-idle stream may not deliver a frame for a long time.
   *
   * @returns Unsubscribe function — call it to release the subscription
   * (the shared EventSource closes when the last subscriber releases).
   */
  subscribeEvents(
    onEvent: (e: RunEvent) => void,
    opts?: { run?: string; host?: string },
    onError?: (e: Event) => void,
    onOpen?: () => void,
  ): () => void {
    if (!opts?.run && !opts?.host) {
      return subscribeSharedFirehose({ onEvent, onError, onOpen });
    }
    const q = new URLSearchParams();
    if (opts?.run) q.set('run', opts.run);
    if (opts?.host) q.set('host', opts.host);
    const es = new EventSource(`/api/events/stream?${q.toString()}`);
    es.onmessage = (m) => onEvent(JSON.parse(m.data) as RunEvent);
    recheckAfterEnd(es, onError);
    if (onOpen) es.onopen = () => onOpen();
    return () => es.close();
  },

  // --- Projects ---

  getProjects(opts?: { customer?: CustomerScope }): Promise<ProjectRow[]> {
    const q = new URLSearchParams();
    setCustomer(q, opts?.customer);
    const qs = q.toString();
    return request<ProjectRow[]>(`/api/projects${qs ? `?${qs}` : ''}`);
  },
  getProject(wsId: string): Promise<ProjectDetail> {
    return request<ProjectDetail>(`/api/projects/${encodeURIComponent(wsId)}`);
  },
  getProjectRuns(wsId: string, params?: ListParams & Cancellable & ListQueryOpts): Promise<RunListRow[]> {
    return requestList<RunListRow>(`/api/projects/${encodeURIComponent(wsId)}/runs`, pageQuery(params), params ?? {});
  },
  getProjectSessions(wsId: string, params?: ListParams & Cancellable & ListQueryOpts): Promise<SessionSummary[]> {
    return requestList<SessionSummary>(`/api/projects/${encodeURIComponent(wsId)}/sessions`, pageQuery(params), params ?? {});
  },
  getProjectCoverage(wsId: string): Promise<ProjectCoverageRow[]> {
    return request<ProjectCoverageRow[]>(`/api/projects/${encodeURIComponent(wsId)}/coverage`);
  },
  getProjectAgents(wsId: string): Promise<AgentSummary[]> {
    return request<AgentSummary[]>(`/api/projects/${encodeURIComponent(wsId)}/agents`);
  },
  getProjectWorkflows(wsId: string): Promise<WorkflowSummary[]> {
    return request<WorkflowSummary[]>(`/api/projects/${encodeURIComponent(wsId)}/workflows`);
  },
  getProjectAutoflows(wsId: string): Promise<AutoflowDefRow[]> {
    return request<AutoflowDefRow[]>(`/api/projects/${encodeURIComponent(wsId)}/autoflows`);
  },
  /** Lazy heavy endpoint — runs run_audit per target.  Fetch in parallel with
   * `getProject` so the overview renders immediately while this resolves. */
  getProjectAssessedPct(wsId: string): Promise<ProjectAssessedPct> {
    return request<ProjectAssessedPct>(
      `/api/projects/${encodeURIComponent(wsId)}/coverage/assessed`,
    );
  },
  getProjectTree(wsId: string, path?: string): Promise<TreeResult> {
    const qs = path ? `?path=${encodeURIComponent(path)}` : '';
    return request<TreeResult>(`/api/projects/${encodeURIComponent(wsId)}/tree${qs}`);
  },
  getProjectSource(wsId: string, path: string): Promise<FileContent> {
    return request<FileContent>(
      `/api/projects/${encodeURIComponent(wsId)}/source?path=${encodeURIComponent(path)}`,
    );
  },
  getProjectFiles(wsId: string): Promise<FileListResult> {
    return request<FileListResult>(`/api/projects/${encodeURIComponent(wsId)}/files`);
  },

  // --- Config (CP Settings) ---

  /** Effective resolved config + per-key provenance. Pass `project` (a
   *  workspace id) to also merge that project's `.rupu/config.toml` layer. */
  getConfig(project?: string): Promise<ConfigView> {
    const qs = project ? `?project=${encodeURIComponent(project)}` : '';
    return request<ConfigView>(`/api/config${qs}`);
  },
  /**
   * Persist a global config edit — either `{ raw }` (full TOML text) or
   * `{ patch }` (flat `dotted.key -> value` edits merged onto the existing
   * file). Reloads `AppState.config` server-side on success, so no restart is
   * needed to observe the change. Throws `ApiError` with the validation
   * message on 400 (unknown key / type mismatch), or 501 when this deploy has
   * no launcher (`rupu cp serve` not running).
   */
  putGlobalConfig(body: ConfigWriteBody): Promise<ConfigWriteResult> {
    return request<ConfigWriteResult>('/api/config/global', {
      method: 'PUT',
      body: JSON.stringify(body),
    });
  },
  /** Set the GLOBAL `[policy].lock` enforced-key list (replaces it wholesale —
   *  pass the full updated list, not a delta). 501 when this deploy has no
   *  launcher. */
  putPolicy(lock: string[]): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>('/api/config/policy', {
      method: 'PUT',
      body: JSON.stringify({ lock }),
    });
  },
  /**
   * Persist a PROJECT config edit (that workspace's `.rupu/config.toml`) —
   * either `{ raw }` (full TOML text) or `{ patch }` (flat `dotted.key ->
   * value` edits). Mirrors `putGlobalConfig`, but REJECTS (400) a write that
   * would set a key already enforced by the GLOBAL `[policy].lock` list —
   * locking is a global-only concept the project layer cannot override.
   */
  putProjectConfig(id: string, body: ConfigWriteBody): Promise<ConfigWriteResult> {
    return request<ConfigWriteResult>(`/api/config/project/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(body),
    });
  },

  /** The customer layer's config view (`GET /api/config?customer=`). */
  getCustomerConfig(slug: string): Promise<ConfigView> {
    return request<ConfigView>(`/api/config?customer=${encodeURIComponent(slug)}`);
  },
  /** Persist a customer-layer config edit (`{ raw }` or `{ patch }`). 400 when
   *  the layer breaks the merged config or sets a globally locked key. */
  async putCustomerConfig(slug: string, body: ConfigWriteBody): Promise<void> {
    await request<unknown>(`/api/config/customer/${encodeURIComponent(slug)}`, {
      method: 'PUT',
      body: JSON.stringify(body),
    });
  },

  // --- Customers ---

  getCustomers(opts?: { archived?: boolean; range?: DashboardRange }): Promise<CustomerRow[]> {
    const q = new URLSearchParams();
    if (opts?.archived) q.set('archived', '1');
    if (opts?.range) q.set('range', opts.range);
    const qs = q.toString();
    return request<CustomerRow[]>(`/api/customers${qs ? `?${qs}` : ''}`);
  },
  getCustomer(slug: string, range?: DashboardRange): Promise<CustomerDetail> {
    const qs = range ? `?range=${range}` : '';
    return request<CustomerDetail>(`/api/customers/${encodeURIComponent(slug)}${qs}`);
  },
  createCustomer(body: NewCustomerBody): Promise<CustomerDto> {
    return request<CustomerDto>('/api/customers', { method: 'POST', body: JSON.stringify(body) });
  },
  updateCustomer(slug: string, patch: CustomerPatch): Promise<CustomerDto> {
    return request<CustomerDto>(`/api/customers/${encodeURIComponent(slug)}`, {
      method: 'PATCH',
      body: JSON.stringify(patch),
    });
  },
  archiveCustomer(slug: string, archived: boolean): Promise<CustomerDto> {
    return request<CustomerDto>(
      `/api/customers/${encodeURIComponent(slug)}/${archived ? 'archive' : 'unarchive'}`,
      { method: 'POST' },
    );
  },
  /** 409 while projects are assigned: an `ApiError` whose `body` parses as a `CustomerConflict`. */
  deleteCustomer(slug: string): Promise<void> {
    return request<void>(`/api/customers/${encodeURIComponent(slug)}`, { method: 'DELETE' });
  },
  /** Replaces any earlier assignment. 409 when the customer is archived. */
  assignProject(slug: string, wsId: string): Promise<ProjectRow> {
    return request<ProjectRow>(
      `/api/customers/${encodeURIComponent(slug)}/projects/${encodeURIComponent(wsId)}`,
      { method: 'PUT' },
    );
  },
  /** 404 when the project is not assigned to `slug`. */
  unassignProject(slug: string, wsId: string): Promise<void> {
    return request<void>(
      `/api/customers/${encodeURIComponent(slug)}/projects/${encodeURIComponent(wsId)}`,
      { method: 'DELETE' },
    );
  },

  // --- Repos ---

  /** List repositories visible to this rupu deployment.
   *  Returns `[]` when the backend has no SCM connectors configured (501). */
  async getRepos(): Promise<RepoEntry[]> {
    try {
      return await request<RepoEntry[]>('/api/repos');
    } catch (e) {
      if (e instanceof ApiError && e.status === 501) return [];
      throw e;
    }
  },

  // --- Model catalog ---

  getModelCatalog(): Promise<CatalogProvider[]> {
    return request<CatalogProvider[]>('/api/models');
  },
  refreshModels(provider?: string): Promise<RefreshOutcome[]> {
    return request<RefreshOutcome[]>('/api/models/refresh', {
      method: 'POST',
      body: JSON.stringify(provider ? { provider } : {}),
    });
  },

  // --- Transcripts ---

  getTranscript(path: string, opts?: { host?: string; run?: string }): Promise<TranscriptResponse> {
    let url = `/api/transcript?path=${encodeURIComponent(path)}`;
    if (opts?.host) url += `&host=${encodeURIComponent(opts.host)}`;
    if (opts?.run) url += `&run=${encodeURIComponent(opts.run)}`;
    return request<TranscriptResponse>(url);
  },

  /**
   * Subscribe to a live transcript stream for an in-progress agent run.
   * The backend sends unnamed SSE data events → arrives on `es.onmessage`.
   *
   * @returns Unsubscribe function — call it to close the EventSource.
   */
  subscribeTranscript(
    path: string,
    /** `id` is the event's line number in the transcript (absent from an
     *  older remote CP, which replays from the start on every reconnect). */
    onEvent: (e: TranscriptEvent, id?: number) => void,
    onError?: (e: Event) => void,
    opts?: { host?: string; run?: string },
  ): () => void {
    let url = `/api/transcript/stream?path=${encodeURIComponent(path)}`;
    if (opts?.host) url += `&host=${encodeURIComponent(opts.host)}`;
    if (opts?.run) url += `&run=${encodeURIComponent(opts.run)}`;
    const es = new EventSource(url);
    es.onmessage = (m) => {
      const id = m.lastEventId ? Number(m.lastEventId) : NaN;
      onEvent(JSON.parse(m.data) as TranscriptEvent, Number.isFinite(id) ? id : undefined);
    };
    closeOnEnd(es);
    if (onError) es.onerror = onError;
    return () => es.close();
  },

  // --- Source preview ---

  /**
   * Fetch a line-numbered slice of a source file around `line`, for the
   * transcript drill-down's "view source" affordance.
   */
  readSource(
    runId: string,
    path: string,
    line: number,
    opts?: { context?: number; host?: string },
  ): Promise<SourceSlice> {
    let url = `/api/runs/${encodeURIComponent(runId)}/source?path=${encodeURIComponent(path)}&line=${line}`;
    if (opts?.context != null) url += `&context=${opts.context}`;
    if (opts?.host) url += `&host=${encodeURIComponent(opts.host)}`;
    return request<SourceSlice>(url);
  },
  /** Fetch the CST subtree around a `path:line:col` for the AST-viewer
   *  affordance. Mirrors `readSource`'s URL shape and remote-run semantics. */
  readAst(
    runId: string,
    path: string,
    line: number,
    col: number,
    opts?: { host?: string },
  ): Promise<AstResponse> {
    let url = `/api/runs/${encodeURIComponent(runId)}/ast?path=${encodeURIComponent(path)}&line=${line}&col=${col}`;
    if (opts?.host) url += `&host=${encodeURIComponent(opts.host)}`;
    return request<AstResponse>(url);
  },
};

/** A transcript stream ends with a named `end` event after `run_complete`;
 *  close on it, or the browser would reconnect (and be told "end" again).
 *  A reconnect after a dropped connection sends `Last-Event-ID` itself, and
 *  the server resumes after it. */
function closeOnEnd(es: EventSource): void {
  es.addEventListener('end', () => es.close());
}

/** A one-run stream ends with `end` (carrying `retry: 15000`) once the run
 *  has finished. The EventSource is kept: it reconnects 15 s later with
 *  `Last-Event-ID`, so an operator's retry of the run streams in. That
 *  planned reconnect is not reported as an error; a real drop still is. */
function recheckAfterEnd(es: EventSource, onError?: (e: Event) => void): void {
  let ended = false;
  es.addEventListener('end', () => {
    ended = true;
  });
  es.addEventListener('message', () => {
    ended = false;
  });
  es.onerror = (e) => {
    if (!ended) onError?.(e);
  };
}

/** `?ws_id=` (or `&ws_id=`) for the finding-id routes, or `''`. */
function wsQuery(wsId: string | null | undefined, sep: '?' | '&'): string {
  return wsId ? `${sep}ws_id=${encodeURIComponent(wsId)}` : '';
}

/** One finding by workspace + id (`POST /api/findings/tags`'s `findings`). */
export interface FindingTarget {
  ws_id: string;
  id: string;
}

export function findingArtifactUrl(id: string, sha256: string, wsId?: string | null): string {
  return `/api/findings/${encodeURIComponent(id)}/artifacts/${encodeURIComponent(sha256)}${wsQuery(wsId, '?')}`;
}

/** Download link for one finding's report (`GET /api/findings/:id/export`),
 *  served as an attachment. */
export function findingExportUrl(id: string, format: FindingExportFormat, wsId?: string | null): string {
  return `/api/findings/${encodeURIComponent(id)}/export?format=${format}${wsQuery(wsId, '&')}`;
}

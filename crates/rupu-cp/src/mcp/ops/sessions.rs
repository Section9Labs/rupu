//! The sessions operator tools, and the message log every run, session and
//! agentiflow has.

use super::{op, OpSpec};
use crate::api::{agents, messages, session_capabilities, session_workflows, sessions};
use http::Method;

pub(super) fn ops() -> Vec<OpSpec> {
    vec![
        op(
            "projects.session_capabilities",
            Method::GET,
            "/api/projects/:id/session-capabilities",
            "Inspect a project's installed skill preset and declared session tools without starting work.\n\n`id` is the registered project ID; `host` is local only. `skill_preset` is rupu-session-v1 (default), rupu-session-full-v1 (the pinned installed suite), or none. The full preset adds an exact expected inventory; missing instructions are diagnostics, not installed or granted tools. Returns frozen skill selections, preload defaults and diagnostics. `effective` is null because no turn is assembled. This read does not resolve credentials or verify provider or connector access.",
        ).query::<session_capabilities::ProjectQuery>(),
        op(
            "sessions.capabilities",
            Method::GET,
            "/api/sessions/:id/capabilities",
            "Inspect a session's frozen skills and its last observed assembled-turn capabilities.\n\n`id` is an active or archived session ID; `host` is local only. Returns skill health, declared tools, settings and orchestration revisions, and effective turn evidence when recorded. `effective_current` distinguishes current evidence from historical observations. Missing evidence stays null; connector accounts do not imply authenticated target access.",
        ).query::<session_capabilities::SessionQuery>(),
        op(
            "sessions.workflows",
            Method::GET,
            "/api/sessions/:id/workflows",
            "Read a session's linked workflow executions with their current recorded state.\n\n`id` is the active or archived session ID; only the directly connected local host is supported. Returns {session_id,host_id,workflows}. Each link retains the original run ID and launch time; attached history has origin=attached and unknown source provenance stays null. Reading never executes work.",
        ).query::<session_workflows::HostQuery>(),
        op(
            "sessions.attach_workflow",
            Method::POST,
            "/api/sessions/:id/workflows",
            "Attach an existing workflow execution to a session without executing it again.\n\n`id` is an active session; `run_id` is an active or archived workflow run from the same project on this CP. Only local host is supported. Returns {session_id,host_id,association}; repeated attachment keeps the original link. The source run, transcripts and graph remain unchanged. A removed original definition or moved historical project path does not fabricate a replacement source revision.",
        ).query::<session_workflows::HostQuery>().body::<session_workflows::AttachBody>(),
        op(
            "projects.workflow_history",
            Method::GET,
            "/api/projects/:id/workflow-history",
            "List a project's recorded workflow executions, including archived runs.\n\n`id` is the registered project ID, on the directly connected local host. `offset` and `limit` (1–100, default 50) page newest-first. `q` defaults to plain case-insensitive text over workflow name, run ID and codename. Explicit `query_mode=syntax` uses the workflow_runs grammar (status, workflow, id, codename, trigger, host, customer, since, until, is); syntax is limited to 4096 UTF-8 bytes and 128 terms. Syntax replies echo query_mode and q; invalid grammar is a structured HTTP 400. Active IDs win over archived copies before filtering, and worker mirrors are excluded. Returns {workspace_id,host_id,runs,next_offset}; rows include canonical run IDs, recorded names, states, dates and archived flags. Unknown project is HTTP 404.",
        ).query::<session_workflows::HistoryQuery>(),
        op(
            "sessions.list",
            Method::GET,
            "/api/sessions",
            "List interactive agent sessions, newest activity first by default.\n\n`sort=archived_at` orders by archive transition before paging, falling back to activity only for legacy records without an archive date.\n\nFilter with `q` (the query line, e.g. `is:active`), `scope`, `since`/`until`, `customer` and `host`, and page with `offset`/`limit`. Returns a JSON array of session rows; with `facets` set, an object `{rows, facets, facets_partial}`.",
        )
        .query::<sessions::SessionsQuery>(),
        op(
            "sessions.get",
            Method::GET,
            "/api/sessions/:id",
            "Get one session's full record.\n\n`id` is the session id; `host` picks a remote host. Returns the session detail: status, agent, limits and totals.",
        )
        .query::<sessions::SessionHostQuery>(),
        op(
            "sessions.turns",
            Method::GET,
            "/api/sessions/:id/runs",
            "List the turns (runs) a session has taken.\n\n`id` is the session id; `host` picks a remote host. Returns a JSON array of the session's runs, one per turn.",
        )
        .query::<sessions::SessionHostQuery>(),
        op(
            "sessions.usage_timeline",
            Method::GET,
            "/api/sessions/:id/usage-timeline",
            "Get a session's token and cost usage over time.\n\n`id` is the session id; `host` picks a remote host. Returns a JSON array of usage points.",
        )
        .query::<sessions::SessionHostQuery>(),
        op(
            "sessions.archive",
            Method::POST,
            "/api/sessions/:id/archive",
            "Archive a session so it leaves the active list.\n\n`id` is the session id; `host` picks a remote host. Returns `{ok, id}` (plus `host_id` for a remote host).",
        )
        .query::<sessions::SessionHostQuery>(),
        op(
            "sessions.restore",
            Method::POST,
            "/api/sessions/:id/restore",
            "Restore an archived session to the active list.\n\n`id` is the session id; `host` picks a remote host. Returns `{ok, id}` (plus `host_id` for a remote host).",
        )
        .query::<sessions::SessionHostQuery>(),
        op(
            "sessions.delete",
            Method::DELETE,
            "/api/sessions/:id",
            "Delete a session and its record permanently.\n\n`id` is the session id; `host` picks a remote host. Returns `{ok, id}` (plus `host_id` for a remote host).",
        )
        .query::<sessions::SessionHostQuery>(),
        op(
            "sessions.start",
            Method::POST,
            "/api/agents/:name/session",
            "Start an interactive agent session.\n\n`name` is the agent; `prompt` is the first message; `mode`, `target`, `working_dir`, `host` and `skills` are optional. Returns `{session_id, host_id}`.",
        )
        .body::<agents::SessionStartBody>()
        .open_world(),
        op(
            "sessions.send",
            Method::POST,
            "/api/sessions/:id/send",
            "Send a message to a live session, starting a new turn.\n\n`id` is the session id; `prompt` is the message and `skills` are skills to invoke (at least one is required). Returns `{run_id, host_id}`, `run_id` the turn's run (what `wait`'s `session_turn` takes).",
        )
        .query::<sessions::SendQuery>()
        .body::<sessions::SendBody>()
        .open_world(),
        op(
            "messages.list",
            Method::GET,
            "/api/{root}/:id/messages",
            "Read the message log of a run, session or agentiflow.\n\n`id` is the root's id (its prefix picks run, session or agentiflow); `after` is a message id to continue from, `limit` caps the page, `kind` filters (comma-separated). Returns the participants and messages.",
        )
        .query::<messages::ListQuery>(),
        op(
            "messages.send",
            Method::POST,
            "/api/{root}/:id/messages",
            "Send an operator message to a live run, session or agentiflow.\n\n`id` is the root's id (its prefix picks run, session or agentiflow); `body` is the text, `to` the recipient (default: the root's default), `urgent` interrupts a running turn. Optional `expected_run_id` requires an explicit exact participant address or lead; the owning host atomically refuses a changed or departed occupant with HTTP 409 and no enqueue. Guarded sends require run.messages.expected_run on remote peers. Returns the message id and its delivery; acceptance does not prove the agent read it.",
        )
        .query::<messages::HostQuery>()
        .body::<messages::PostBody>(),
        op(
            "sessions.stop",
            Method::POST,
            "/api/sessions/:id/stop",
            "Stop a session: cancel its running and queued turns, end its worker, leave its message space and mark it stopped.\n\n`id` is the session id (local sessions only: a remote `host` is `HTTP 501`). Returns `{ok, id}` once the record says stopped; `HTTP 404` for an unknown session, `HTTP 409` for an archived one. A stopped session refuses `sessions.send` (`HTTP 409`) until `rupu session attach` reactivates it. To free an idle session's worker without cancelling anything, use `sessions.hibernate`.",
        )
        .query::<sessions::SessionHostQuery>()
        .destructive(),
        op(
            "sessions.hibernate",
            Method::POST,
            "/api/sessions/:id/hibernate",
            "Release an idle session's worker process now, cancelling nothing.\n\n`id` is the session id (local sessions only: a remote `host` is `HTTP 501`). The session stays idle, keeps its queue and its place in its message space, and its next `sessions.send` starts a fresh worker. Returns `{ok, id}` (also when it had no worker running); `HTTP 409` while a turn runs, turns are queued or claimed, for a session in `ask` permission mode, or an archived one; `HTTP 404` for an unknown session. Idle workers also hibernate on their own after `[session].worker_idle_timeout_secs` (default 30 minutes).",
        )
        .query::<sessions::SessionHostQuery>()
        .idempotent(),
        op(
            "sessions.compact",
            Method::POST,
            "/api/sessions/:id/compact",
            "Compact a session's stored conversation now, summarizing its older turns.\n\n`id` is the session id; `window` sizes it against a context window (tokens) other than the session's own. Starts the compaction detached and returns `HTTP 202` `{ok, id, log}`: the history is rewritten when it ends, and a failure is written to `log`. `HTTP 409` while a turn is running or for an archived session.",
        )
        .query::<sessions::SessionHostQuery>()
        .body::<sessions::CompactBody>()
        .open_world(),
    ]
}

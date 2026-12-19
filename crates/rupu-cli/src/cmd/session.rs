use crate::cmd::completers::{active_session_ids, archived_session_ids, session_ids};
use crate::cmd::run::{
    canonicalize_if_exists, resolve_clone_dest, standalone_issue_ref, standalone_repo_ref,
    standalone_workspace_strategy,
};
use crate::cmd::transcript::{
    render_pretty_transcript_event, truncate_single_line, TranscriptPrettyContext,
};
use crate::cmd::ui::{LiveViewMode, UiPrefs};
use crate::output::entity_table::{CellValue, EntityTable};
use crate::output::formats::OutputFormat;
use crate::output::palette::{self, BRAND, DIM};
use crate::output::printer::{
    sanitize_terminal_text, visible_len, wrap_block_with_ansi, wrap_with_ansi,
};
use crate::output::report::{self, CollectionOutput, DetailOutput};
use crate::output::rich_payload::{
    render_assistant_content, render_payload, render_payload_preview_lines, render_tool_input,
    RenderedPayload,
};
use crate::output::viewport::ViewportState;
use crate::output::TranscriptHistoryPager;
use crate::paths;
use crate::standalone_run_metadata::{
    metadata_path_for_run, write_metadata, StandaloneRunMetadata,
};
use anyhow::Context;
use chrono::{DateTime, Utc};
use clap::{Args as ClapArgs, Subcommand};
use clap_complete::ArgValueCompleter;
use comfy_table::Cell;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use crossterm::style::Print;
use crossterm::terminal;
use crossterm::terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use rupu_agent::{load_agent, resolve_mode};
use rupu_config::PricingConfig;
use rupu_providers::types::{Message, StreamEvent};
use rupu_runtime::argv::{RunArgv, SessionWorker};
use rupu_runtime::provider_factory;
use rupu_runtime::services::session_compaction as compaction;
use rupu_runtime::session_commands::{
    parse_attach_command, AttachCommand, RoutedAttachCommand, SLASH_COMMANDS,
};
use rupu_runtime::sessions::{
    archived_sessions_dir, delete_session_owned_artifacts, load_sessions_in_scope,
    parse_session_record, session_dir, session_record_path, sessions_dir, SessionPruneReport,
    SessionRecord, SessionRunRecord, SessionScope, SessionStatus, StoredSession,
};
use rupu_runtime::spawn::{spawn_detached, SpawnSpec};
use rupu_runtime::WorkerKind;
use rupu_tools::PermissionMode;
use rupu_transcript::{
    Event as TranscriptEvent, FileEditKind, JsonlReader, JsonlWriter, RunMode, RunStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::warn;
use ulid::Ulid;

#[derive(Subcommand, Debug)]
pub enum Action {
    /// Start a persistent agent session.
    Start(Box<StartArgs>),
    /// List persistent agent sessions.
    List(ListArgs),
    /// Show session details.
    Show {
        /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
        #[arg(add = ArgValueCompleter::new(session_ids))]
        session_id: String,
        #[arg(long, value_enum)]
        view: Option<LiveViewMode>,
        /// Disable colored output (also honored: `NO_COLOR` env var).
        #[arg(long)]
        no_color: bool,
        /// Force pager. Default: page when stdout is a tty.
        #[arg(long, conflicts_with = "no_pager")]
        pager: bool,
        /// Disable pager.
        #[arg(long, conflicts_with = "pager")]
        no_pager: bool,
    },
    /// Per-turn token series across every run this session recorded.
    UsageTimeline {
        /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
        #[arg(add = ArgValueCompleter::new(session_ids))]
        session_id: String,
    },
    /// Archive an inactive session and its owned transcripts.
    Archive {
        /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
        #[arg(add = ArgValueCompleter::new(active_session_ids))]
        session_id: String,
    },
    /// Restore an archived session and its owned transcripts.
    Restore {
        /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
        #[arg(add = ArgValueCompleter::new(archived_session_ids))]
        session_id: String,
    },
    /// Permanently delete a session and its owned transcripts.
    Delete(DeleteArgs),
    /// Delete archived sessions older than a cutoff.
    Prune(PruneArgs),
    /// Send a follow-up prompt to an existing session.
    Send(SendArgs),
    /// Attach to the current or last run in a session.
    Attach {
        /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
        #[arg(add = ArgValueCompleter::new(active_session_ids))]
        session_id: String,
        #[arg(long, value_enum)]
        view: Option<LiveViewMode>,
    },
    /// Stop a session: cancel its running and queued turns.
    ///
    /// Stopping is cancellation: it ends the session's worker and the turn it
    /// is running (recorded aborted), drops every queued turn and leaves the
    /// session's message space. A stopped session refuses `rupu session send`
    /// until `rupu session attach` reactivates it. To free an idle session's
    /// worker without cancelling anything, use `rupu session hibernate`.
    Stop {
        /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
        #[arg(add = ArgValueCompleter::new(active_session_ids))]
        session_id: String,
    },
    /// Release an idle session's worker now, cancelling nothing.
    ///
    /// The worker process exits; the session stays idle, keeps its queue and
    /// its place in its message space, and its next `send` starts a fresh
    /// worker. Refused (exit 1) while a turn runs, turns are queued or
    /// claimed, or for a session in `ask` permission mode (its next worker
    /// needs a fresh approval handoff). Idle workers also hibernate on their
    /// own after `[session].worker_idle_timeout_secs` (default 30 minutes).
    Hibernate(HibernateArgs),
    /// Compact a session's stored conversation (summarize older turns now).
    Compact {
        /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
        #[arg(add = ArgValueCompleter::new(active_session_ids))]
        session_id: String,
        /// Context-window size (tokens) to size compaction against. Overrides
        /// the session's stored `contextWindowTokens`; required for sessions
        /// created before that field existed.
        #[arg(long)]
        window: Option<u32>,
        /// The compaction id the control plane recorded before starting
        /// this command, so it takes over that marker rather than refusing it.
        #[arg(long, hide = true)]
        compaction_id: Option<String>,
    },
    #[command(name = "_worker", hide = true)]
    RunWorker(RunWorkerArgs),
    #[command(name = "_run-turn", hide = true)]
    RunTurn(RunTurnArgs),
}

#[derive(ClapArgs, Debug, Clone)]
pub struct StartArgs {
    /// Explicit revision-bound project notes for the first turn.
    #[arg(long, value_parser = parse_project_notes, conflicts_with = "idle", requires = "workspace_id")]
    pub project_notes: Option<rupu_runtime::session_notes::ProjectNotesInput>,
    /// Immutable exact tool ceiling as a JSON array; [] denies all tools.
    #[arg(long)]
    pub tool_ceiling: Option<String>,
    /// Exact global definition/project proof; separate from ordinary name lookup.
    #[arg(long, hide = true)]
    pub exact_agent_definition: Option<String>,
    /// Private authenticated CP handoff; not an operator/model option.
    #[arg(long, hide = true)]
    pub approval_channel: bool,
    /// Exact configured MCP tool identities as a JSON array; omit for host defaults.
    #[arg(long)]
    pub mcp_tools: Option<String>,
    /// Opaque discovery revision required with a nonempty explicit MCP selection.
    #[arg(long)]
    pub mcp_catalog_revision: Option<String>,
    /// Declared runtime tool grant for every turn, replacing the agent's list. Repeatable.
    #[arg(long = "tool", value_name = "TOOL", conflicts_with = "no_tools")]
    pub tools: Vec<String>,
    /// Declare no tools; context-owned ambient and origin grants still apply.
    #[arg(long, conflicts_with = "tools")]
    pub no_tools: bool,
    /// Reasoning depth for an explicit provider and model.
    #[arg(long, requires_all = ["provider", "model"], value_parser = ["auto", "low", "medium", "high", "max"])]
    pub effort: Option<String>,
    /// Installed Rupu skill preset for a new builtin session, or `none`.
    #[arg(long, value_parser = ["rupu-session-v1", "rupu-session-full-v1", "none"])]
    pub skill_preset: Option<String>,
    /// Agent name (matches an `agents/*.md` file).
    pub agent: String,
    /// Provider account for the first and later turns (requires --model).
    #[arg(long, requires = "model")]
    pub provider: Option<String>,
    /// Model identifier for the first and later turns.
    #[arg(long)]
    pub model: Option<String>,
    /// Registered project identity supplied by the control plane.
    #[arg(long, hide = true)]
    pub workspace_id: Option<String>,
    /// Create an idle session without a first turn or provider worker.
    #[arg(long, conflicts_with_all = ["target", "prompt", "prompt_flag", "into"])]
    pub idle: bool,
    /// Optional target reference, e.g. `github:owner/repo#42`.
    pub target: Option<String>,
    /// Optional initial user message. Defaults to `go` if omitted. Leading
    /// `/skill` tokens invoke those skills in the first turn.
    pub prompt: Option<String>,
    /// Initial user message via flag (preferred over the positional `prompt`;
    /// lets a caller pass a prompt without it being parsed as a target).
    #[arg(long = "prompt")]
    pub prompt_flag: Option<String>,
    /// Override permission mode (`bypass` | `readonly`; a session cannot run in `ask` mode).
    #[arg(long)]
    pub mode: Option<String>,
    /// Don't render tokens as they arrive, for every turn in this session. The
    /// request still streams on the wire, so long responses can't hit the
    /// request timeout.
    #[arg(long)]
    pub no_stream: bool,
    /// For repo targets: clone into this directory instead of `./<repo>/`.
    #[arg(long, value_name = "PATH")]
    pub into: Option<PathBuf>,
    /// Start the first turn without auto-attaching.
    #[arg(long)]
    pub detach: bool,
    /// Live renderer mode when auto-attaching.
    #[arg(long, value_enum)]
    pub view: Option<LiveViewMode>,
    /// Engagement profile(s) every turn of the session runs under — the asset
    /// domain(s) findings are validated against (e.g. `network`, `binary`).
    /// Repeatable or comma-separated. Empty = the `code` path.
    #[arg(
        long = "engagement-profile",
        visible_alias = "engagement-profiles",
        value_name = "ID",
        value_delimiter = ','
    )]
    pub engagement_profiles: Vec<String>,
    /// A skill every turn of the session is given beside the agent's own
    /// (`name`, `global:name` or `project:name`). Repeatable.
    #[arg(long = "skill", value_name = "SKILL")]
    pub skills: Vec<String>,
    /// A skill whose instructions go into the session's system prompt.
    /// Repeatable.
    #[arg(long = "preload-skill", value_name = "SKILL")]
    pub preload_skills: Vec<String>,
}

#[derive(ClapArgs, Debug, Clone, Default)]
pub struct ListArgs {
    /// Include both active and archived sessions.
    #[arg(long, conflicts_with = "archived")]
    pub all: bool,
    /// Show only archived sessions.
    #[arg(long, conflicts_with = "all")]
    pub archived: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct SendArgs {
    /// Exact project-note revisions to prepare for this existing local session.
    #[arg(long, value_name = "JSON", value_parser = parse_project_notes)]
    pub project_notes: Option<rupu_runtime::session_notes::ProjectNotesInput>,
    /// Private authenticated CP handoff; not an operator/model option.
    #[arg(long, hide = true)]
    pub approval_channel: bool,
    /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
    #[arg(add = ArgValueCompleter::new(active_session_ids))]
    pub session_id: String,
    /// Follow-up prompt to send as the session's next turn. Optional when
    /// the turn invokes a skill. Leading `/skill` tokens (`/pdf summarize
    /// it`) invoke those skills, as `--skill` does.
    #[arg(required_unless_present = "skills")]
    pub prompt: Option<String>,
    /// A skill to invoke in this turn (`name`, `global:name` or
    /// `project:name`): any installed skill, granted or not. Its
    /// instructions go ahead of the prompt, and the session may load it
    /// from then on. Repeatable.
    #[arg(long = "skill", value_name = "SKILL")]
    pub skills: Vec<String>,
    /// Start the turn without auto-attaching.
    #[arg(long)]
    pub detach: bool,
    /// Live renderer mode when auto-attaching.
    #[arg(long, value_enum)]
    pub view: Option<LiveViewMode>,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct DeleteArgs {
    /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
    #[arg(add = ArgValueCompleter::new(session_ids))]
    pub session_id: String,
    /// Confirm the permanent deletion (required). A session whose worker
    /// is still running is refused even with `--force`; stop it first.
    #[arg(long)]
    pub force: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct PruneArgs {
    /// Retention cutoff, e.g. `30d`, `12h`, or `1w`.
    #[arg(long, value_name = "DURATION")]
    pub older_than: Option<String>,
    /// Preview deletions without removing files.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct RunTurnArgs {
    #[arg(skip)]
    pub project_notes: Option<rupu_project_notes::FrozenNotes>,
    #[arg(long)]
    pub session_id: String,
    #[arg(long)]
    pub run_id: String,
    #[arg(long)]
    pub prompt: String,
    /// The skills the operator invoked in this turn, resolved when it was
    /// sent; the worker carries them from the turn's request.
    #[arg(skip)]
    pub operator_skills: Vec<rupu_skills::FrozenSkill>,
}

#[derive(ClapArgs, Debug, Clone)]
pub struct RunWorkerArgs {
    /// Private authenticated CP handoff; not an operator/model option.
    #[arg(long, hide = true)]
    pub approval_channel: bool,
    #[arg(long)]
    pub session_id: String,
}

/// The palette status a [`SessionStatus`] shows as in the session views.
trait SessionStatusUi {
    fn ui_status(self) -> crate::output::palette::Status;
}

impl SessionStatusUi for SessionStatus {
    fn ui_status(self) -> crate::output::palette::Status {
        match self {
            Self::Idle => crate::output::palette::Status::Skipped,
            Self::Running => crate::output::palette::Status::Working,
            Self::Failed => crate::output::palette::Status::Failed,
            Self::Stopped => crate::output::palette::Status::Awaiting,
        }
    }
}

enum AttachExit {
    Detach,
    Quit,
}

enum SessionInput {
    Submit(String),
    Cancelled,
    Empty,
}

enum AttachControl {
    Continue,
    Exit(AttachExit),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionTurnRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_notes: Option<rupu_project_notes::FrozenNotes>,
    #[serde(default)]
    managed_ownership_recorded: bool,
    /// Ownership is attached to this turn, never inferred from its warm worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_owner: Option<rupu_runtime::managed_work::OwnerStamp>,
    version: u32,
    request_id: String,
    run_id: String,
    prompt: String,
    transcript_path: PathBuf,
    enqueued_at: DateTime<Utc>,
    /// When `true` the worker runs on-demand compaction instead of a normal
    /// agent turn. The `prompt` field is set to `"[compact]"` and ignored by
    /// the runner; only the transcript and run bookkeeping are used.
    #[serde(default)]
    compact: bool,
    /// The skills `session send --skill` invoked, resolved at send time
    /// (spec 2026-10-12 §5.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    operator_skills: Vec<rupu_skills::FrozenSkill>,
}

impl SessionTurnRequest {
    /// The newest request version this rupu runs. A request is queued at
    /// [`Self::written_version`].
    const VERSION: u32 = 6;

    /// Preserve legacy requests; a frozen project-note input needs version 6
    /// so an older worker refuses it instead of silently dropping context.
    fn written_version(&self) -> u32 {
        if self.project_notes.is_some() {
            6
        } else if self.managed_ownership_recorded || self.managed_owner.is_some() {
            5
        } else if self.operator_skills.is_empty() {
            1
        } else {
            2
        }
    }

    /// The turn the worker runs for this request.
    fn turn_args(&self, session_id: &str) -> RunTurnArgs {
        RunTurnArgs {
            project_notes: self.project_notes.clone(),
            session_id: session_id.to_owned(),
            run_id: self.run_id.clone(),
            prompt: self.prompt.clone(),
            operator_skills: self.operator_skills.clone(),
        }
    }
}

#[derive(Serialize)]
struct SessionListRow {
    session_id: String,
    /// Codename (stored, else derived for legacy sessions).
    codename: String,
    agent: String,
    scope: String,
    status: String,
    target: Option<String>,
    active_run_id: Option<String>,
    updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived_at: Option<String>,
    /// The customer the session is attributed to — `customer` (the one its
    /// record holds, else its workspace's current assignment) and
    /// `customer_derived` — serialized whenever known (`customer: null` = no
    /// customer), so a coordinator listing this host over SSH can tell "no
    /// customer" from an older rupu. `None` (an assignment that could not be
    /// read) omits both keys.
    #[serde(flatten)]
    customer: Option<rupu_cp::customers::RowCustomer>,
}

#[derive(Serialize)]
struct SessionListCsvRow {
    session_id: String,
    agent: String,
    scope: String,
    status: String,
    target: String,
    active_run_id: String,
    updated_at: String,
    codename: String,
}

#[derive(Serialize)]
struct SessionListReport {
    kind: &'static str,
    version: u8,
    rows: Vec<SessionListRow>,
}

struct SessionListOutput {
    report: SessionListReport,
    csv_rows: Vec<SessionListCsvRow>,
    prefs: UiPrefs,
}

#[derive(Serialize)]
struct SessionShowItem {
    session_id: String,
    agent: String,
    scope: String,
    status: String,
    provider: String,
    model: String,
    permission_mode: String,
    target: Option<String>,
    repo_ref: Option<String>,
    issue_ref: Option<String>,
    workspace_path: String,
    transcripts_dir: String,
    active_run_id: Option<String>,
    last_run_id: Option<String>,
    active_pid: Option<u32>,
    total_turns: u32,
    total_tokens_in: u64,
    total_tokens_out: u64,
    created_at: String,
    updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived_at: Option<String>,
    last_error: Option<String>,
    runs: Vec<SessionRunView>,
}

#[derive(Serialize)]
struct SessionRunView {
    run_id: String,
    prompt: String,
    status: Option<String>,
    started_at: String,
    completed_at: Option<String>,
    transcript_path: String,
    total_tokens_in: u64,
    total_tokens_out: u64,
    error: Option<String>,
}

#[derive(Serialize)]
struct SessionShowReport {
    kind: &'static str,
    version: u8,
    item: SessionShowItem,
}

struct SessionShowOutput {
    prefs: UiPrefs,
    scope: SessionScope,
    session: SessionRecord,
    view_mode: LiveViewMode,
    report: SessionShowReport,
}

#[derive(Serialize)]
struct SessionPruneCsvRow {
    session_id: String,
    scope: String,
    status: String,
    updated_at: String,
    action: String,
}

struct SessionPruneOutput {
    report: SessionPruneReport,
    csv_rows: Vec<SessionPruneCsvRow>,
}

impl CollectionOutput for SessionListOutput {
    type JsonReport = SessionListReport;
    type CsvRow = SessionListCsvRow;

    fn command_name(&self) -> &'static str {
        "session list"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.csv_rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&[
            "session_id",
            "agent",
            "scope",
            "status",
            "target",
            "active_run_id",
            "updated_at",
            "codename",
        ])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        println!(
            "{}",
            render_session_list_table(&self.report, &self.prefs, Utc::now())
        );
        Ok(())
    }
}

/// Build the `session list` human table: compacted ids, lifecycle glyphs
/// on SCOPE/STATUS, empty-column suppression, and a summary line.
/// Extracted from `render_table` so it can be asserted directly against
/// its returned string instead of through captured stdout. `now` is a
/// parameter so tests are deterministic; `render_table` passes `Utc::now()`.
fn render_session_list_table(
    report: &SessionListReport,
    prefs: &UiPrefs,
    now: DateTime<Utc>,
) -> String {
    let mut table = EntityTable::new(
        prefs,
        prefs.render_opts(),
        vec![
            "SESSION", "NAME", "AGENT", "SCOPE", "STATUS", "TARGET", "RUN", "UPDATED",
        ],
    )
    .with_summary("session");
    for row in &report.rows {
        // A malformed stored timestamp must not make the session
        // invisible — fall back to the raw text rather than dropping
        // the row.
        let updated = match DateTime::parse_from_rfc3339(&row.updated_at) {
            Ok(dt) => CellValue::Timestamp(dt.with_timezone(&Utc)),
            Err(_) => CellValue::Text(row.updated_at.clone()),
        };
        table = table.row(vec![
            CellValue::Id(row.session_id.clone()),
            CellValue::Name(row.codename.clone()),
            CellValue::Text(row.agent.clone()),
            CellValue::Status(row.scope.clone()),
            CellValue::Status(row.status.clone()),
            row.target
                .clone()
                .map(CellValue::Text)
                .unwrap_or(CellValue::Missing),
            row.active_run_id
                .clone()
                .map(CellValue::Id)
                .unwrap_or(CellValue::Missing),
            updated,
        ]);
    }
    table.render(now)
}

impl DetailOutput for SessionShowOutput {
    type JsonReport = SessionShowReport;

    fn command_name(&self) -> &'static str {
        "session show"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn render_human(&self) -> anyhow::Result<()> {
        let width = terminal::size()
            .map(|(value, _)| value.max(40) as usize)
            .unwrap_or(100);
        let body = render_session_show_snapshot(
            &self.session,
            self.scope,
            self.view_mode,
            &self.prefs,
            width,
        );
        crate::cmd::ui::paginate(&body, &self.prefs)
    }
}

fn render_session_show_snapshot(
    session: &SessionRecord,
    scope: SessionScope,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
    width: usize,
) -> String {
    let mut rows = vec![
        render_session_show_header_line(session, view_mode, width),
        String::new(),
        retained_session_kv_row(
            "scope",
            scope.as_str(),
            width,
            crate::output::palette::Status::Active,
        ),
        retained_session_kv_row(
            "status",
            &session_status_detail(session),
            width,
            session.status.ui_status(),
        ),
    ];
    if let Some(route) = session_route_detail(session) {
        rows.push(retained_session_kv_row(
            "route",
            &route,
            width,
            crate::output::palette::Status::Active,
        ));
    }
    rows.push(retained_session_kv_row(
        "workspace",
        &session_workspace_detail(session),
        width,
        crate::output::palette::Status::Active,
    ));
    rows.push(retained_session_kv_row(
        "transcript",
        &truncate_single_line(&session.transcripts_dir.display().to_string(), 96),
        width,
        crate::output::palette::Status::Active,
    ));
    rows.push(retained_session_kv_row(
        "usage",
        &session_usage_detail(session),
        width,
        crate::output::palette::Status::Active,
    ));
    rows.push(retained_session_kv_row(
        "created",
        &session.created_at.to_rfc3339(),
        width,
        crate::output::palette::Status::Active,
    ));
    rows.push(retained_session_kv_row(
        "updated",
        &session.updated_at.to_rfc3339(),
        width,
        crate::output::palette::Status::Active,
    ));
    if let Some(error) = session
        .last_error
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        rows.push(retained_session_kv_row(
            "last error",
            error,
            width,
            crate::output::palette::Status::Failed,
        ));
    }
    rows.push(String::new());
    rows.extend(render_session_show_run_rows(
        session, view_mode, prefs, width,
    ));
    rows.push(String::new());
    rows.push(render_session_show_footer_line(session, view_mode, width));
    rows.join("\n") + "\n"
}

fn render_session_show_header_line(
    session: &SessionRecord,
    view_mode: LiveViewMode,
    width: usize,
) -> String {
    let agent = truncate_single_line(&session.agent_name, 24);
    let sid = truncate_single_line(&session.session_id, 24);
    let mut buf = String::new();
    let _ = palette::write_colored(&mut buf, "▶", BRAND);
    buf.push(' ');
    let _ = palette::write_bold_colored(&mut buf, "session show", BRAND);
    buf.push_str("  ");
    let _ = palette::write_bold_colored(&mut buf, &agent, BRAND);
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, &sid, DIM);
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, view_mode.as_str(), DIM);
    truncate_ansi_line(&buf, width)
}

fn render_session_show_footer_line(
    session: &SessionRecord,
    view_mode: LiveViewMode,
    width: usize,
) -> String {
    retained_session_kv_row(
        "view",
        &format!(
            "{}  ·  runs {}  ·  current {}",
            view_mode.as_str(),
            session.runs.len(),
            session
                .active_run_id
                .as_deref()
                .or(session.last_run_id.as_deref())
                .map(crate::output::ids::compact_id)
                .unwrap_or_else(|| "none".into())
        ),
        width,
        session.status.ui_status(),
    )
}

fn render_session_show_run_rows(
    session: &SessionRecord,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
    width: usize,
) -> Vec<String> {
    if session.runs.is_empty() {
        return vec![render_session_show_section_header(
            "runs",
            "no runs yet",
            width,
        )];
    }

    let mut rows = vec![render_session_show_section_header(
        "runs",
        "recent turns",
        width,
    )];
    for run in session.runs.iter().rev().take(10) {
        let status = run
            .status
            .map(|value| format!("{:?}", value).to_lowercase())
            .unwrap_or_else(|| "running".into());
        let prompt = truncate_single_line(&run.prompt, 96);
        let detail = format!(
            "{}  ·  {}  ·  {}",
            crate::output::ids::compact_id(&run.run_id),
            status,
            prompt
        );
        rows.extend(render_session_show_event_lines(
            session_run_status_ui(run.status),
            "run",
            &detail,
            width,
            "",
        ));

        match view_mode {
            LiveViewMode::Focused => {}
            LiveViewMode::Compact => {
                let preview = format!(
                    "transcript {}  ·  in {} out {}",
                    truncate_single_line(&run.transcript_path.display().to_string(), 60),
                    run.total_tokens_in,
                    run.total_tokens_out
                );
                rows.extend(render_session_show_event_lines(
                    crate::output::palette::Status::Active,
                    "",
                    &preview,
                    width,
                    "│  ",
                ));
            }
            LiveViewMode::Full => {
                let timing = format!(
                    "started {}{}",
                    run.started_at.to_rfc3339(),
                    run.completed_at
                        .map(|value| format!("  ·  completed {}", value.to_rfc3339()))
                        .unwrap_or_default()
                );
                rows.extend(render_session_show_event_lines(
                    crate::output::palette::Status::Active,
                    "",
                    &timing,
                    width,
                    "│  ",
                ));
                let usage = format!(
                    "transcript {}  ·  in {} out {}  ·  {}ms",
                    truncate_single_line(&run.transcript_path.display().to_string(), 60),
                    run.total_tokens_in,
                    run.total_tokens_out,
                    run.duration_ms
                );
                rows.extend(render_session_show_event_lines(
                    crate::output::palette::Status::Active,
                    "",
                    &usage,
                    width,
                    "│  ",
                ));
                if let Some(error) = run
                    .error
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                {
                    rows.extend(render_session_show_event_lines(
                        crate::output::palette::Status::Failed,
                        "",
                        &truncate_single_line(error, 88),
                        width,
                        "│  ",
                    ));
                }
                rows.extend(render_session_show_transcript_rows(run, prefs, width));
            }
        }
    }
    rows
}

fn render_session_show_transcript_rows(
    run: &SessionRunRecord,
    prefs: &UiPrefs,
    width: usize,
) -> Vec<String> {
    let mut rows = Vec::new();
    let iter = match JsonlReader::iter(&run.transcript_path) {
        Ok(iter) => iter,
        Err(err) => {
            rows.extend(render_session_show_event_lines(
                crate::output::palette::Status::Failed,
                "",
                &format!(
                    "transcript unavailable  ·  {}",
                    truncate_single_line(&err.to_string(), 88)
                ),
                width,
                "│  ",
            ));
            return rows;
        }
    };

    for event in iter {
        match event {
            Ok(event) => rows.extend(render_session_show_transcript_event_rows(
                &transcript_event_lines(&event, LiveViewMode::Full, prefs),
                width,
            )),
            Err(err) => rows.extend(render_session_show_event_lines(
                crate::output::palette::Status::Failed,
                "",
                &format!(
                    "transcript parse error  ·  {}",
                    truncate_single_line(&err.to_string(), 88)
                ),
                width,
                "│  ",
            )),
        }
    }

    rows
}

fn render_session_show_transcript_event_rows(
    lines: &[SessionViewLine],
    width: usize,
) -> Vec<String> {
    let mut rendered = Vec::new();
    for line in lines {
        let prefix = if line.continuation {
            {
                let mut value = String::new();
                let _ = palette::write_colored(&mut value, "│", DIM);
                value.push_str("    ");
                value
            }
        } else {
            let mut value = String::new();
            let _ = palette::write_colored(&mut value, "│", DIM);
            value.push_str("  ");
            let _ = palette::write_bold_colored(
                &mut value,
                &line.status.glyph().to_string(),
                line.status.color(),
            );
            value.push(' ');
            value
        };
        let content_width = width.saturating_sub(visible_len(&prefix)).max(1);
        let wrapped = wrap_block_with_ansi(&line.text, content_width);
        for (idx, segment) in wrapped.into_iter().enumerate() {
            let text = if idx == 0 {
                format!("{prefix}{segment}")
            } else {
                let mut continuation = String::new();
                let _ = palette::write_colored(&mut continuation, "│", DIM);
                continuation.push_str("    ");
                format!("{continuation}{segment}")
            };
            rendered.push(truncate_ansi_line(&text, width));
        }
    }
    rendered
}

fn render_session_show_section_header(label: &str, detail: &str, width: usize) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, BRAND);
    if !detail.is_empty() {
        let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
        let _ = palette::write_colored(&mut buf, detail, DIM);
    }
    truncate_ansi_line(&buf, width)
}

fn render_session_show_event_lines(
    status: crate::output::palette::Status,
    label: &str,
    detail: &str,
    width: usize,
    prefix: &str,
) -> Vec<String> {
    let raw = if label.is_empty() {
        detail.to_string()
    } else {
        retained_session_event_line(status, label, detail)
    };
    let available = width.saturating_sub(visible_len(prefix)).max(12);
    let wrapped = wrap_block_with_ansi(&raw, available);
    if wrapped.is_empty() {
        return vec![prefix.to_string()];
    }
    wrapped
        .into_iter()
        .enumerate()
        .map(|(idx, line)| {
            let row_prefix = if idx == 0 {
                prefix.to_string()
            } else if prefix.is_empty() {
                "│  ".to_string()
            } else {
                prefix.to_string()
            };
            truncate_ansi_line(&format!("{row_prefix}{line}"), width)
        })
        .collect()
}

fn session_run_status_ui(status: Option<RunStatus>) -> crate::output::palette::Status {
    match status {
        Some(RunStatus::Ok) => crate::output::palette::Status::Complete,
        Some(RunStatus::Error) => crate::output::palette::Status::Failed,
        Some(RunStatus::Aborted) => crate::output::palette::Status::Awaiting,
        None => crate::output::palette::Status::Working,
    }
}

impl CollectionOutput for SessionPruneOutput {
    type JsonReport = SessionPruneReport;
    type CsvRow = SessionPruneCsvRow;

    fn command_name(&self) -> &'static str {
        "session prune"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.csv_rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&["session_id", "scope", "status", "updated_at", "action"])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        let mut table = crate::output::tables::new_table();
        table.set_header(vec!["SESSION", "SCOPE", "STATUS", "UPDATED", "ACTION"]);
        for row in &self.report.rows {
            table.add_row(vec![
                Cell::new(&row.session_id),
                Cell::new(&row.scope),
                Cell::new(&row.status),
                Cell::new(&row.updated_at),
                Cell::new(&row.action),
            ]);
        }
        println!("{table}");
        Ok(())
    }
}

pub async fn handle(
    action: Action,
    global_format: Option<OutputFormat>,
    absolute: bool,
    all_columns: bool,
) -> ExitCode {
    let result = match action {
        Action::Start(args) => start(*args).await,
        Action::List(args) => list(args, global_format, absolute, all_columns).await,
        Action::Show {
            session_id,
            view,
            no_color,
            pager,
            no_pager,
        } => {
            let pager_flag = if pager {
                Some(true)
            } else if no_pager {
                Some(false)
            } else {
                None
            };
            show(&session_id, view, no_color, pager_flag, global_format).await
        }
        Action::UsageTimeline { session_id } => usage_timeline(&session_id, global_format),
        Action::Archive { session_id } => archive(&session_id).await,
        Action::Restore { session_id } => restore(&session_id).await,
        Action::Delete(args) => delete(args).await,
        Action::Prune(args) => prune(args, global_format).await,
        Action::Send(args) => send(args).await,
        Action::Attach { session_id, view } => attach(&session_id, view).await,
        Action::Stop { session_id } => stop(&session_id).await,
        Action::Hibernate(args) => hibernate(args),
        Action::Compact {
            session_id,
            window,
            compaction_id,
        } => compact(&session_id, window, compaction_id).await,
        Action::RunWorker(args) => run_worker(args).await,
        Action::RunTurn(args) => run_turn(args).await,
    };
    match result {
        Ok(()) => ExitCode::from(0),
        Err(e)
            if matches!(
                e.downcast_ref::<rupu_runtime::session_mcp::Error>(),
                Some(rupu_runtime::session_mcp::Error::Stale)
            ) =>
        {
            let _ = crate::output::diag::fail(e);
            ExitCode::from(75)
        }
        Err(e) => crate::output::diag::fail(e),
    }
}

pub fn ensure_output_format(action: &Action, format: OutputFormat) -> anyhow::Result<()> {
    let (command_name, supported) = match action {
        Action::List(_) => ("session list", report::TABLE_JSON_CSV),
        Action::Show { .. } => ("session show", report::TABLE_JSON),
        Action::UsageTimeline { .. } => ("session usage-timeline", report::TABLE_JSON_CSV),
        Action::Archive { .. } => ("session archive", report::TABLE_ONLY),
        Action::Restore { .. } => ("session restore", report::TABLE_ONLY),
        Action::Delete(_) => ("session delete", report::TABLE_ONLY),
        Action::Prune(_) => ("session prune", report::TABLE_JSON_CSV),
        Action::Start(_) => ("session start", report::TABLE_ONLY),
        Action::Send(_) => ("session send", report::TABLE_ONLY),
        Action::Attach { .. } => ("session attach", report::TABLE_ONLY),
        Action::Stop { .. } => ("session stop", report::TABLE_ONLY),
        Action::Hibernate(_) => ("session hibernate", report::TABLE_ONLY),
        Action::Compact { .. } => ("session compact", report::TABLE_ONLY),
        Action::RunWorker(_) => ("session _worker", report::TABLE_ONLY),
        Action::RunTurn(_) => ("session _run-turn", report::TABLE_ONLY),
    };
    crate::output::formats::ensure_supported(command_name, format, supported)
}

async fn list(
    args: ListArgs,
    global_format: Option<OutputFormat>,
    absolute: bool,
    all_columns: bool,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let mut rows = Vec::new();
    let scopes: &[SessionScope] = if args.all {
        &[SessionScope::Active, SessionScope::Archived]
    } else if args.archived {
        &[SessionScope::Archived]
    } else {
        &[SessionScope::Active]
    };
    // Each row's customer: the session record's (a slug or `null`), else —
    // a session that predates customers — its workspace's current
    // assignment (derived). A workspace whose assignment cannot be
    // read does not fail the listing: its rows omit the customer keys (one
    // warning per workspace on stderr), never claiming "no customer".
    let mut customers =
        rupu_cp::customers::CustomerLookup::new(rupu_workspace::CustomerStore::new(&global));
    for &scope in scopes {
        for stored in load_sessions_in_scope(&global, scope)? {
            if let Some(warning) = stored.newer_warning() {
                eprintln!("{warning}");
            }
            let (session, status) = match stored {
                StoredSession::Current(mut session) => {
                    if scope == SessionScope::Active
                        && reconcile_stale_session(&mut session)
                        && std::env::var_os("RUPU_SESSION_READ_ONLY").is_none()
                    {
                        write_session(&global, scope, &session)?;
                    }
                    let status = session.status.as_str().to_string();
                    (session, status)
                }
                StoredSession::Newer { record, .. } => (record, "newer rupu".to_string()),
            };
            let customer = customers.attribute_for_listing(
                rupu_transcript::Recorded::of(&session.customer),
                &session.workspace_id,
            );
            rows.push(SessionListRow {
                customer: customer.map(Into::into),
                session_id: session.session_id.clone(),
                codename: crate::output::codename::display_codename(
                    session.codename.as_deref(),
                    &session.session_id,
                    Some(&session.agent_name),
                ),
                agent: session.agent_name.clone(),
                scope: scope.as_str().to_string(),
                status,
                target: session.target.clone(),
                active_run_id: session.active_run_id.clone(),
                updated_at: session.updated_at.to_rfc3339(),
                archived_at: session.archived_at.map(|time| time.to_rfc3339()),
            });
        }
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at.clone()));
    let csv_rows = rows
        .iter()
        .map(|row| SessionListCsvRow {
            session_id: row.session_id.clone(),
            codename: row.codename.clone(),
            agent: row.agent.clone(),
            scope: row.scope.clone(),
            status: row.status.clone(),
            target: row.target.clone().unwrap_or_default(),
            active_run_id: row.active_run_id.clone().unwrap_or_default(),
            updated_at: row.updated_at.clone(),
        })
        .collect();
    // UI prefs only — lock does not apply (I-7). Must never be fatal: this
    // runs unconditionally before `emit_collection` branches on format, so a
    // malformed config.toml would otherwise take down `--format json` and
    // `--format csv` too, not just the human table that actually consumes
    // `prefs` (C-1). `current_dir`/`project_root_for` failures degrade the
    // same way — fall back to the global-only (or default) config rather
    // than propagating.
    let pwd = std::env::current_dir().ok();
    let project_root = pwd
        .as_deref()
        .and_then(|pwd| paths::project_root_for(pwd).ok().flatten());
    let cfg = match pwd.as_deref() {
        Some(pwd) => Ok(paths::load_config_for_display(
            &global,
            project_root.as_deref(),
            pwd,
            false,
        )),
        None => rupu_config::layer_files(rupu_config::LayerPaths::global_only(
            &global.join("config.toml"),
        )),
    }
    .unwrap_or_default();
    let prefs =
        UiPrefs::resolve(&cfg.ui, false, None, None, None).with_table_flags(absolute, all_columns);
    let output = SessionListOutput {
        report: SessionListReport {
            kind: "session_list",
            version: 1,
            rows,
        },
        csv_rows,
        prefs,
    };
    report::emit_collection(global_format, &output)
}

async fn show(
    session_id: &str,
    view: Option<LiveViewMode>,
    no_color: bool,
    pager_flag: Option<bool>,
    global_format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let (mut session, scope) = read_session(&global, session_id)?;
    if scope == SessionScope::Active
        && reconcile_stale_session(&mut session)
        && std::env::var_os("RUPU_SESSION_READ_ONLY").is_none()
    {
        write_session(&global, scope, &session)?;
    }
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    // UI prefs only — lock does not apply (I-7)
    let cfg = paths::load_config_for_display(&global, project_root.as_deref(), &pwd, false);
    let prefs = UiPrefs::resolve(&cfg.ui, no_color, None, pager_flag, view);
    let view_mode = prefs.live_view;
    let output = SessionShowOutput {
        prefs,
        scope,
        session: session.clone(),
        view_mode,
        report: SessionShowReport {
            kind: "session_show",
            version: 1,
            item: SessionShowItem {
                session_id: session.session_id.clone(),
                agent: session.agent_name.clone(),
                scope: scope.as_str().to_string(),
                status: session.status.as_str().to_string(),
                provider: session.provider_name.clone(),
                model: session.model.clone(),
                permission_mode: session.permission_mode.clone(),
                target: session.target.clone(),
                repo_ref: session.repo_ref.clone(),
                issue_ref: session.issue_ref.clone(),
                workspace_path: session.workspace_path.display().to_string(),
                transcripts_dir: session.transcripts_dir.display().to_string(),
                active_run_id: session.active_run_id.clone(),
                last_run_id: session.last_run_id.clone(),
                active_pid: session.active_pid,
                total_turns: session.total_turns,
                total_tokens_in: session.total_tokens_in,
                total_tokens_out: session.total_tokens_out,
                created_at: session.created_at.to_rfc3339(),
                updated_at: session.updated_at.to_rfc3339(),
                archived_at: session.archived_at.map(|time| time.to_rfc3339()),
                last_error: session.last_error.clone(),
                runs: session
                    .runs
                    .iter()
                    .map(|run| SessionRunView {
                        run_id: run.run_id.clone(),
                        prompt: run.prompt.clone(),
                        status: run
                            .status
                            .map(|value| format!("{:?}", value).to_lowercase()),
                        started_at: run.started_at.to_rfc3339(),
                        completed_at: run.completed_at.map(|value| value.to_rfc3339()),
                        transcript_path: run.transcript_path.display().to_string(),
                        total_tokens_in: run.total_tokens_in,
                        total_tokens_out: run.total_tokens_out,
                        error: run.error.clone(),
                    })
                    .collect(),
            },
        },
    };
    report::emit_detail(global_format, &output)
}

/// Build the per-call token series for one session: every `usage` event
/// across the session's turn transcripts — each turn's dispatched sub-agents
/// and compaction calls included — labeled by the turn's run.
///
/// The same labelled set and the same fold
/// ([`rupu_orchestrator::usage_summary::transcripts_usage`]'s `points`) as `rupu-cp`'s local
/// `/api/sessions/:id/usage-timeline` branch, so a remote session's chart
/// cannot silently disagree with a local one. A turn whose transcript is
/// missing contributes no points rather than failing the whole series.
fn build_session_usage_timeline(
    global: &Path,
    session_id: &str,
) -> anyhow::Result<Vec<rupu_orchestrator::usage_summary::TurnPoint>> {
    let (session, _scope) = read_session(global, session_id)?;
    let run_store = rupu_orchestrator::RunStore::new(global.join("runs"));
    let labeled: Vec<(String, PathBuf)> = session
        .runs
        .iter()
        .filter(|r| r.transcript_path.is_file())
        .flat_map(|r| {
            rupu_orchestrator::usage_summary::with_dispatch_children(
                &run_store,
                &r.run_id,
                &r.transcript_path,
            )
        })
        .collect();
    Ok(
        rupu_orchestrator::usage_summary::transcripts_usage(&labeled)
            .points
            .clone(),
    )
}

#[derive(Serialize)]
struct SessionUsageTimelineReport {
    kind: &'static str,
    version: u8,
    rows: Vec<rupu_orchestrator::usage_summary::TurnPoint>,
}

#[derive(Serialize)]
struct SessionUsageTimelineCsvRow {
    turn: u64,
    run_id: String,
    tokens_in: u64,
    tokens_out: u64,
    tokens_cached: u64,
}

struct SessionUsageTimelineOutput {
    report: SessionUsageTimelineReport,
    csv_rows: Vec<SessionUsageTimelineCsvRow>,
}

impl CollectionOutput for SessionUsageTimelineOutput {
    type JsonReport = SessionUsageTimelineReport;
    type CsvRow = SessionUsageTimelineCsvRow;

    fn command_name(&self) -> &'static str {
        "session usage-timeline"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.csv_rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&["turn", "run_id", "tokens_in", "tokens_out", "tokens_cached"])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        let mut table = crate::output::tables::new_table();
        table.set_header(vec!["TURN", "RUN", "IN", "OUT", "CACHED"]);
        for row in &self.report.rows {
            table.add_row(vec![
                Cell::new(row.turn),
                Cell::new(&row.label),
                Cell::new(row.tokens_in),
                Cell::new(row.tokens_out),
                Cell::new(row.tokens_cached),
            ]);
        }
        println!("{table}");
        Ok(())
    }
}

fn usage_timeline(session_id: &str, global_format: Option<OutputFormat>) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let rows = build_session_usage_timeline(&global, session_id)?;
    let csv_rows = rows
        .iter()
        .map(|p| SessionUsageTimelineCsvRow {
            turn: p.turn,
            run_id: p.label.clone(),
            tokens_in: p.tokens_in,
            tokens_out: p.tokens_out,
            tokens_cached: p.tokens_cached,
        })
        .collect();
    let output = SessionUsageTimelineOutput {
        report: SessionUsageTimelineReport {
            kind: "session_usage_timeline",
            version: 1,
            rows,
        },
        csv_rows,
    };
    report::emit_collection(global_format, &output)
}

fn has_approval_start_channel() -> bool {
    #[cfg(unix)]
    {
        crate::session_approval_channel::has_start()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

async fn start(args: StartArgs) -> anyhow::Result<()> {
    #[cfg(unix)]
    if args.approval_channel {
        crate::session_approval_channel::accept_start()?;
    }
    start_in(args, paths::global_dir()?, std::env::current_dir()?).await
}

async fn start_in(args: StartArgs, global: PathBuf, pwd: PathBuf) -> anyhow::Result<()> {
    let (session, first_turn) = prepare_start(&args, global.clone(), pwd).await?;
    let cfg_paths = paths::config_paths(
        &global,
        session.project_root.as_deref(),
        session
            .launch_dir
            .as_deref()
            .unwrap_or(&session.workspace_path),
    )?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    let selection = if args.provider.is_some() || args.model.is_some() || args.effort.is_some() {
        // Persist selection before the worker can read the record. Besides
        // freezing identity, this suppresses a definition/config fallback
        // chain for an explicit selection on the first and later turns.
        let settings = rupu_runtime::session_settings::SessionSettings {
            provider: args.provider.clone(),
            model: args.model.clone(),
            effort: args.effort.clone(),
            ..Default::default()
        };
        settings.validate_with_config(&cfg)?;
        Some(settings)
    } else {
        None
    };
    // Freeze before publishing a session or admitting its first turn.
    let notes = prepare_project_notes(&global, &session, args.project_notes.as_ref())?;
    write_session(&global, SessionScope::Active, &session)?;
    if let Some(settings) = selection {
        settings.save_with_config(
            &session_dir(&global, SessionScope::Active, &session.session_id),
            &cfg,
        )?;
    }
    if args.idle {
        println!("session: {}", session.session_id);
        return Ok(());
    }
    let run_id = enqueue_turn_request_frozen(
        &global,
        &session.session_id,
        first_turn.prompt,
        first_turn.invoked,
        notes,
    )?;
    finish_turn_launch(&session.session_id, &run_id, args.detach, args.view).await
}

/// Freeze identity, configuration and the first message before writing or
/// enqueuing any turn. Kept separate so this boundary can be tested without
/// spawning a worker or making a provider request.
async fn prepare_start(
    args: &StartArgs,
    global: PathBuf,
    pwd: PathBuf,
) -> anyhow::Result<(SessionRecord, rupu_skills::SlashTurn)> {
    prepare_start_with_approval(args, global, pwd, has_approval_start_channel()).await
}

// The production caller obtains this bit only from the already-detached
// private socket. Keeping preparation pure makes the first-turn gate testable.
fn requested_tool_ceiling(args: &StartArgs) -> anyhow::Result<Option<Vec<String>>> {
    let ceiling = args
        .tool_ceiling
        .as_deref()
        .map(|raw| -> anyhow::Result<Vec<String>> {
            anyhow::ensure!(raw.len() <= 65536, "tool_ceiling is too large");
            Ok(serde_json::from_str(raw)?)
        })
        .transpose()?;
    if let Some(names) = &ceiling {
        let remote: Vec<rupu_runtime::session_mcp::ToolRef> = args
            .mcp_tools
            .as_deref()
            .map(|raw| -> anyhow::Result<_> {
                anyhow::ensure!(raw.len() <= 65536, "MCP selection is too large");
                Ok(serde_json::from_str(raw)?)
            })
            .transpose()?
            .unwrap_or_default();
        rupu_runtime::session_mcp::validate_request(
            Some(&remote),
            args.mcp_catalog_revision.as_deref(),
        )?;
        rupu_tools::tool_ceiling::validate_names(
            names,
            &rupu_tools::ToolCatalog::builtin(),
            remote.iter().map(|tool| tool.local_name()),
        )?;
    }
    Ok(ceiling)
}

async fn prepare_start_with_approval(
    args: &StartArgs,
    global: PathBuf,
    pwd: PathBuf,
    approval_available: bool,
) -> anyhow::Result<(SessionRecord, rupu_skills::SlashTurn)> {
    if let Some(notes) = &args.project_notes {
        notes.validate().map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            !args.idle
                && args.agent == rupu_agent::builtin::SESSION_AGENT_NAME
                && args.workspace_id.as_deref() == Some(notes.project_id.as_str()),
            "initial project notes require a prompted builtin session in the exact project"
        );
    }
    let tool_ceiling = requested_tool_ceiling(args)?;
    anyhow::ensure!(
        !args.idle
            || (args.prompt.is_none()
                && args.prompt_flag.is_none()
                && args.target.is_none()
                && args.into.is_none()),
        "idle session creation cannot include a prompt, target, or clone directory"
    );
    if args.mode.as_deref() == Some("ask") && !approval_available {
        anyhow::bail!(
            "session start does not support `ask` mode; use `--mode bypass` or `--mode readonly`"
        );
    }
    #[cfg(not(unix))]
    anyhow::ensure!(
        args.exact_agent_definition.is_none(),
        "exact global conversation unsupported on this platform"
    );
    #[cfg(unix)]
    let exact = session_exact_agent::load_start(args, &global, &pwd)?;
    paths::ensure_dir(&global)?;
    paths::ensure_dir(&paths::sessions_dir(&global))?;

    let project_root =
        if args.agent == rupu_agent::builtin::SESSION_AGENT_NAME || args.workspace_id.is_some() {
            // A registered project needs no .rupu marker, and must not accidentally
            // borrow an ancestor project's definition/configuration scope.
            Some(pwd.canonicalize()?)
        } else {
            paths::project_root_for(&pwd)?
        };
    let project_agents_parent = project_root.as_ref().map(|p| p.join(".rupu"));
    #[cfg(unix)]
    let mut spec = if let Some(loaded) = &exact {
        rupu_agent::loader::validate_loaded_agent_in(
            &loaded.spec,
            &global,
            project_agents_parent.as_deref(),
            &[],
        )?;
        loaded.spec.clone()
    } else {
        load_agent(&global, project_agents_parent.as_deref(), &args.agent)?
    };
    #[cfg(not(unix))]
    let mut spec = load_agent(&global, project_agents_parent.as_deref(), &args.agent)?;
    let cfg_paths = paths::config_paths(&global, project_root.as_deref(), &pwd)?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    let initial_settings = rupu_runtime::session_settings::SessionSettings {
        provider: args.provider.clone(),
        model: args.model.clone(),
        tools: if args.no_tools || !args.tools.is_empty() {
            Some(args.tools.clone())
        } else {
            None
        },
        effort: args.effort.clone(),
        ..Default::default()
    };
    initial_settings.validate_with_config(&cfg)?;
    initial_settings.apply(&mut spec);
    let builtin = spec.name == rupu_agent::builtin::SESSION_AGENT_NAME;
    anyhow::ensure!(
        builtin || args.skill_preset.is_none(),
        "skill presets apply only to rupu-session"
    );
    let skill_plan = if builtin {
        Some(rupu_runtime::session_skill_preset::plan_for(
            &skill_dirs(&global, project_root.as_deref()),
            args.skill_preset.as_deref(),
            &args.skills,
            &args.preload_skills,
        )?)
    } else {
        None
    };
    let mut selected_skills = args.skills.clone();
    let mut preload_skills = args.preload_skills.clone();
    if let Some(plan) = &skill_plan {
        selected_skills.extend(plan.selection());
        preload_skills.extend(plan.preload_defaults.clone());
    }
    let (skill_index, skill_prompt) = freeze_session_skills(
        &global,
        project_root.as_deref(),
        &spec,
        selected_skills,
        preload_skills,
    )
    .await?;

    let parse = |s: &str| PermissionMode::parse(s).ok();
    let cli_mode = args
        .mode
        .as_deref()
        .map(PermissionMode::parse)
        .transpose()?;
    let agent_mode = spec.permission_mode.as_deref().and_then(parse);
    let global_mode = cfg.permission_mode.as_deref().and_then(parse);
    let mode = resolve_mode(cli_mode, agent_mode, None, global_mode);
    if matches!(mode, PermissionMode::Ask) && !approval_available {
        anyhow::bail!(
            "sessions require a non-interactive permission mode; use `--mode bypass` or `--mode readonly`"
        );
    }

    let resolver = crate::accounts::resolver_for_home(&cfg, &global);
    // No run exists yet at this point, so this SCM traffic is not attributed
    // to a ledger. A run-routing FlowSink would close this; see the netflow
    // per-run plan.
    let scm_registry = Arc::new(
        rupu_scm::Registry::discover(&resolver, &cfg, Arc::new(rupu_netflow::NullSink)).await,
    );

    let effective_prompt = args.prompt_flag.clone().or_else(|| args.prompt.clone());
    let (run_target, user_message) = match args.target.as_deref() {
        None => (
            None,
            effective_prompt.clone().unwrap_or_else(|| "go".into()),
        ),
        Some(s) => match crate::run_target::parse_run_target(s) {
            Ok(t) => (
                Some(t),
                effective_prompt.clone().unwrap_or_else(|| "go".into()),
            ),
            Err(_) => {
                let combined = match effective_prompt.as_deref() {
                    Some(p) => format!("{s} {p}"),
                    None => s.to_string(),
                };
                (None, combined)
            }
        },
    };
    // Leading `/skill` tokens invoke those skills in the first turn, as
    // `session send` takes them.
    let first_turn = rupu_runtime::assembly::resolve_slash_skills(
        &skill_dirs(&global, project_root.as_deref()),
        &skill_index,
        &user_message,
    )
    .await?;

    let agent_system_prompt = match run_target.as_ref() {
        Some(t) => format!(
            "{}\n\n## Run target\n\n{}",
            spec.system_prompt,
            crate::run_target::format_run_target_for_prompt(t)
        ),
        None => spec.system_prompt.clone(),
    };

    let workspace_path: PathBuf = match run_target.as_ref() {
        Some(crate::run_target::RunTarget::Repo {
            platform,
            owner,
            repo,
            ..
        })
        | Some(crate::run_target::RunTarget::Pr {
            platform,
            owner,
            repo,
            ..
        }) => {
            let r = rupu_scm::RepoRef {
                platform: *platform,
                owner: owner.clone(),
                repo: repo.clone(),
            };
            let (_account, conn) = scm_registry.repo_for(&r, Some(pwd.as_path()), None)?;
            let (dest, _guard) = resolve_clone_dest(&pwd, repo, args.into.as_deref(), false)?;
            eprintln!("  cloning {}/{} → {}", owner, repo, dest.display());
            conn.clone_to(&r, &dest).await?;
            dest
        }
        _ => pwd.clone(),
    };

    if let Err(err) = crate::cmd::repos::auto_track_checkout(&global, &workspace_path) {
        warn!(path = %workspace_path.display(), error = %err, "failed to auto-track checkout");
    }

    let ws_store = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    };
    if let Some(expected) = &args.workspace_id {
        let workspace = ws_store
            .load(expected)?
            .ok_or_else(|| anyhow::anyhow!("registered project {expected} no longer exists"))?;
        anyhow::ensure!(
            Path::new(&workspace.path).canonicalize()? == workspace_path.canonicalize()?,
            "registered project path changed; reload before starting the session"
        );
    }
    #[cfg(unix)]
    let ws = if let Some(loaded) = &exact {
        // Do not update or path-deduplicate the reviewed registration.
        toml::from_str::<rupu_workspace::Workspace>(&loaded.registration_raw)?
    } else {
        rupu_workspace::upsert(&ws_store, &workspace_path)?
    };
    #[cfg(not(unix))]
    let ws = rupu_workspace::upsert(&ws_store, &workspace_path)?;
    anyhow::ensure!(
        args.workspace_id.as_ref().is_none_or(|id| id == &ws.id),
        "registered project identity changed; reload before starting the session"
    );
    // A bad or unloadable engagement profile fails the start, not a turn.
    crate::findings_opts::resolve_engagement(&global, &workspace_path, &args.engagement_profiles)?;

    let provider_name = provider_factory::resolve_provider_name(
        spec.provider.as_deref(),
        cfg.default_provider.as_deref(),
    );
    let model = provider_factory::resolve_model(
        spec.model.as_deref(),
        cfg.default_model.as_deref(),
        provider_factory::openai_compatible_params(&provider_name, &cfg.providers)
            .as_ref()
            .map(|p| p.default_model.as_str()),
    );

    if args.provider.is_some() || spec.name == rupu_agent::builtin::SESSION_AGENT_NAME {
        anyhow::ensure!(
            provider_factory::is_dispatchable_provider(&provider_name, &cfg.providers),
            "provider {provider_name} is not configured on this Rupu instance"
        );
    }

    // Freeze before writing a session or starting a provider worker. Explicit
    // empty performs no registry reads or metadata/credential requests.
    let requested_mcp = args
        .mcp_tools
        .as_deref()
        .map(
            |text| -> anyhow::Result<Vec<rupu_runtime::session_mcp::ToolRef>> {
                anyhow::ensure!(text.len() <= 65536, "MCP selection is too large");
                Ok(serde_json::from_str(text)?)
            },
        )
        .transpose()?;
    rupu_runtime::session_mcp::validate_request(
        requested_mcp.as_deref(),
        args.mcp_catalog_revision.as_deref(),
    )?;
    let mcp_tools = if requested_mcp.as_ref().is_some_and(Vec::is_empty) {
        rupu_runtime::session_mcp::FrozenSelection::default()
    } else {
        let registry = rupu_config::mcp::Registry::load(&global)?;
        rupu_runtime::session_mcp::freeze(
            &registry,
            &rupu_mcp_client::HostCredentials::for_global(&global),
            requested_mcp.as_deref(),
            args.mcp_catalog_revision.as_deref(),
        )
        .await?
    };

    if let Some(ceiling) = &tool_ceiling {
        rupu_tools::tool_ceiling::validate_names(
            ceiling,
            &rupu_tools::ToolCatalog::builtin(),
            mcp_tools
                .tools
                .iter()
                .map(|tool| tool.identity.local_name()),
        )?;
    }

    let mode_str = mode.as_str().to_string();

    let repo_ref = standalone_repo_ref(run_target.as_ref(), &workspace_path);
    let issue_ref = standalone_issue_ref(run_target.as_ref());
    let workspace_strategy =
        standalone_workspace_strategy(run_target.as_ref(), &workspace_path, false);
    let session_id = format!("ses_{}", Ulid::new());
    let transcripts_dir = paths::transcripts_dir(&global, project_root.as_deref());
    paths::ensure_dir(&transcripts_dir)?;
    let now = Utc::now();
    #[cfg(unix)]
    let exact_global_agent = if let Some(loaded) = &exact {
        // Last observation before persisting the fully assembled session. The
        // captured AgentSpec stays authoritative; no subsequent name lookup.
        rupu_runtime::exact_agent::load(&global, &loaded.review.binding, &pwd)?;
        Some(rupu_runtime::sessions::ExactSessionAgent {
            binding: serde_json::to_string(&loaded.review.binding)?,
            fallbacks: loaded.spec.fallbacks.clone(),
        })
    } else {
        None
    };
    #[cfg(not(unix))]
    let exact_global_agent = None;
    let session = SessionRecord {
        exact_global_agent,
        version: SessionRecord::VERSION,
        session_id: session_id.clone(),
        agent_name: spec.name.clone(),
        builtin_harness: spec.name == rupu_agent::builtin::SESSION_AGENT_NAME,
        scoped_reads_version: builtin.then_some(rupu_agent::builtin::SESSION_READS_VERSION),
        builtin_tools_preset: (builtin && initial_settings.tools.is_none())
            .then(|| rupu_agent::builtin::SESSION_TOOLS_PRESET.to_owned()),
        skill_preset_diagnostics: skill_plan
            .as_ref()
            .map(|plan| plan.diagnostics.clone())
            .unwrap_or_default(),
        skill_preset: skill_plan.map(|plan| plan.preset),
        codename: Some(
            rupu_codename::Codename::crew_only(rupu_codename::crew_for(&session_id))
                .child(rupu_codename::role_word(&spec.name), None)
                .to_string(),
        ),
        description: spec.description.clone(),
        provider_name,
        auth_mode: spec.auth,
        model,
        agent_system_prompt,
        agent_tools: spec.tools.clone(),
        tool_ceiling,
        mcp_tools: Some(mcp_tools),
        messaging: spec.messaging,
        max_turns: spec.max_turns.unwrap_or(50),
        permission_mode: mode_str,
        no_stream: args.no_stream,
        anthropic_oauth_prefix: spec.anthropic_oauth_prefix,
        anthropic_prompt_cache: spec.anthropic_prompt_cache,
        effort: spec.effort,
        thinking_display: spec.thinking_display,
        context_window: spec.context_window,
        output_format: spec.output_format,
        output_schema: spec.output_schema.clone(),
        anthropic_task_budget: spec.anthropic_task_budget,
        anthropic_context_management: spec.anthropic_context_management,
        anthropic_speed: spec.anthropic_speed,
        cyber: spec.cyber,
        dispatchable_agents: spec.dispatchable_agents.clone(),
        dispatchable_workflows: spec.dispatchable_workflows.clone(),
        findings_profile: spec.findings_profile,
        engagement_profiles: args.engagement_profiles.clone(),
        workspace_id: ws.id,
        workspace_path: canonicalize_if_exists(&workspace_path),
        project_root,
        launch_dir: Some(pwd.clone()),
        customer: Some(cfg_paths.customer_slug.clone()),
        transcripts_dir,
        repo_ref,
        issue_ref,
        target: if run_target.is_some() {
            args.target.clone()
        } else {
            None
        },
        workspace_strategy,
        created_at: now,
        updated_at: now,
        archived_at: None,
        status: SessionStatus::Idle,
        active_run_id: None,
        active_transcript_path: None,
        active_pid: None,
        worker_pid: None,
        worker_binary_mtime: None,
        last_run_id: None,
        last_transcript_path: None,
        last_error: None,
        total_turns: 0,
        total_tokens_in: 0,
        total_tokens_out: 0,
        total_tokens_cached: 0,
        message_history: Vec::new(),
        runs: Vec::new(),
        concerns: spec.concerns.clone(),
        max_tokens: spec.max_tokens,
        context_window_tokens: spec.context_window_tokens,
        compact_at_percent: spec.compact_at_percent,
        model_limits: None,
        history_source_transcript: None,
        skill_index,
        skill_prompt,
        loaded_skills: Vec::new(),
        unseen_messages: Vec::new(),
    };
    Ok((session, first_turn))
}

fn parse_project_notes(
    text: &str,
) -> Result<rupu_runtime::session_notes::ProjectNotesInput, String> {
    if text.len() > 4096 {
        return Err("Project-note selection is too large".into());
    }
    let input: rupu_runtime::session_notes::ProjectNotesInput =
        serde_json::from_str(text).map_err(|_| "Invalid project-note selection".to_string())?;
    input.validate()?;
    Ok(input)
}

fn project_notes_store(
    global: &Path,
    session: &SessionRecord,
) -> anyhow::Result<rupu_project_notes::ProjectNotesStore> {
    let workspace = rupu_workspace::WorkspaceStore {
        root: global.join("workspaces"),
    }
    .load(&session.workspace_id)?
    .ok_or_else(|| anyhow::anyhow!("The session's project is unavailable"))?;
    anyhow::ensure!(
        workspace.id == session.workspace_id,
        "Project registry identity changed"
    );
    let path = Path::new(&workspace.path).canonicalize()?;
    anyhow::ensure!(
        path == session.workspace_path.canonicalize()?,
        "The session's project path changed"
    );
    Ok(rupu_project_notes::ProjectNotesStore::new(
        global,
        &workspace.id,
        &path,
    )?)
}

fn prepare_project_notes(
    global: &Path,
    session: &SessionRecord,
    input: Option<&rupu_runtime::session_notes::ProjectNotesInput>,
) -> anyhow::Result<Option<rupu_project_notes::FrozenNotes>> {
    input
        .map(|input| {
            anyhow::ensure!(
                input.project_id == session.workspace_id,
                "The session's project changed. Review selected notes before sending."
            );
            let frozen = input
                .freeze(&project_notes_store(global, session)?)
                .map_err(anyhow::Error::msg)?;
            // Also bound the escaped model input before worker admission, not merely
            // the source bodies. This check creates no provider or run.
            rupu_agent::project_notes::PreparedProjectNotes::new(
                &session.session_id,
                "run_preflight",
                frozen.clone(),
            )
            .map_err(anyhow::Error::msg)?;
            Ok(frozen)
        })
        .transpose()
}

fn validate_frozen_project_notes(
    global: &Path,
    session: &SessionRecord,
    frozen: &rupu_project_notes::FrozenNotes,
) -> anyhow::Result<()> {
    frozen.validate()?;
    let store = project_notes_store(global, session)?;
    anyhow::ensure!(frozen.project_id == session.workspace_id && frozen.project_binding == store.project_binding(),
        "The session's project changed after its notes were prepared. Review the turn before sending again.");
    Ok(())
}

async fn send(args: SendArgs) -> anyhow::Result<()> {
    #[cfg(unix)]
    if args.approval_channel {
        crate::session_approval_channel::accept_start()?;
    }
    let global = paths::global_dir()?;
    let (mut session, scope) = read_session(&global, &args.session_id)?;
    ensure_active_scope(scope, "session send")?;
    ensure_not_compacting(&global, scope, &session.session_id)?;
    if reconcile_stale_session(&mut session) {
        write_session(&global, scope, &session)?;
    }
    if session.status == SessionStatus::Stopped {
        anyhow::bail!("session {} is stopped", session.session_id);
    }
    let mut operator_skills = resolve_send_skills(&global, &session, &args.skills).await?;
    // Leading `/skill` tokens in the prompt invoke skills too, after the
    // `--skill` ones; a name either binds from the other layer is refused.
    let held: Vec<rupu_skills::FrozenSkill> = session
        .skill_index
        .iter()
        .chain(&operator_skills)
        .cloned()
        .collect();
    let turn = rupu_runtime::assembly::resolve_slash_skills(
        &skill_dirs(&global, session.project_root.as_deref()),
        &held,
        args.prompt.as_deref().unwrap_or_default(),
    )
    .await?;
    for f in turn.invoked {
        if !operator_skills.contains(&f) {
            operator_skills.push(f);
        }
    }
    launch_turn_with_notes(
        &global,
        &session.session_id,
        turn.prompt,
        operator_skills,
        args.project_notes,
        args.detach,
        args.view,
    )
    .await
}

/// The skills `session send --skill` invokes, resolved against the
/// session's layers and its frozen set before anything is enqueued.
async fn resolve_send_skills(
    global: &Path,
    session: &SessionRecord,
    entries: &[String],
) -> anyhow::Result<Vec<rupu_skills::FrozenSkill>> {
    let dirs = skill_dirs(global, session.project_root.as_deref());
    let invoked =
        rupu_runtime::assembly::resolve_operator_skills(&dirs, &session.skill_index, entries)
            .await?;
    Ok(invoked)
}

async fn launch_turn_with_notes(
    global: &Path,
    session_id: &str,
    prompt: String,
    operator_skills: Vec<rupu_skills::FrozenSkill>,
    project_notes: Option<rupu_runtime::session_notes::ProjectNotesInput>,
    detach: bool,
    view: Option<LiveViewMode>,
) -> anyhow::Result<()> {
    let run_id = enqueue_turn_request_with_notes(
        global,
        session_id,
        prompt,
        operator_skills,
        project_notes,
    )?;

    finish_turn_launch(session_id, &run_id, detach, view).await
}

async fn finish_turn_launch(
    session_id: &str,
    run_id: &str,
    detach: bool,
    view: Option<LiveViewMode>,
) -> anyhow::Result<()> {
    if detach {
        println!("session: {session_id}");
        println!("run: {run_id}");
        println!("attach: rupu session attach {session_id}");
        return Ok(());
    }

    attach(session_id, view).await
}

fn launch_turn_detached(global: &Path, session_id: &str, prompt: String) -> anyhow::Result<String> {
    enqueue_turn_request(global, session_id, prompt, Vec::new())
}

fn enqueue_turn_request(
    global: &Path,
    session_id: &str,
    prompt: String,
    operator_skills: Vec<rupu_skills::FrozenSkill>,
) -> anyhow::Result<String> {
    enqueue_turn_request_with_notes(global, session_id, prompt, operator_skills, None)
}

fn enqueue_turn_request_with_notes(
    global: &Path,
    session_id: &str,
    prompt: String,
    operator_skills: Vec<rupu_skills::FrozenSkill>,
    project_notes: Option<rupu_runtime::session_notes::ProjectNotesInput>,
) -> anyhow::Result<String> {
    let (session, _) = read_session(global, session_id)?;
    let frozen = prepare_project_notes(global, &session, project_notes.as_ref())?;
    enqueue_turn_request_frozen(global, session_id, prompt, operator_skills, frozen)
}

fn enqueue_turn_request_frozen(
    global: &Path,
    session_id: &str,
    prompt: String,
    operator_skills: Vec<rupu_skills::FrozenSkill>,
    project_notes: Option<rupu_project_notes::FrozenNotes>,
) -> anyhow::Result<String> {
    let (mut session, scope) = read_session(global, session_id)?;
    ensure_active_scope(scope, "session send")?;
    if reconcile_stale_session(&mut session) {
        write_session(global, scope, &session)?;
    }
    if session.status == SessionStatus::Stopped {
        anyhow::bail!("session {} is stopped", session.session_id);
    }

    if let Some(notes) = &project_notes {
        validate_frozen_project_notes(global, &session, notes)?;
        rupu_agent::project_notes::PreparedProjectNotes::new(
            &session.session_id,
            "run_preflight",
            notes.clone(),
        )
        .map_err(anyhow::Error::msg)?;
    }
    let run_id = format!("run_{}", Ulid::new());
    // Fence admission before creating/reusing a worker or publishing a turn.
    // The durable intent remains unresolved if any later publication fails.
    let admission = begin_managed_session_turn(
        global,
        session_id,
        &run_id,
        "session_turn",
        &session.transcripts_dir,
    )?;
    let managed_owner = admission.as_ref().map(|owner| owner.stamp().clone());
    // Held until the request is in the queue: a worker retiring meanwhile
    // either sees it or is gone before we pick a worker.
    let _worker_lease = acquire_worker_lease(global, scope, &session.session_id)?;
    let worker_pid = ensure_session_worker(global, &mut session, scope)?;

    let transcript_path = session.transcripts_dir.join(format!("{run_id}.jsonl"));
    let request_id = Ulid::new().to_string();
    let enqueued_at = Utc::now();
    if session.status != SessionStatus::Running {
        session.status = SessionStatus::Running;
        session.active_run_id = Some(run_id.clone());
        session.active_transcript_path = Some(transcript_path.clone());
        session.active_pid = Some(worker_pid);
        clear_session_live_usage(global, scope, &session.session_id)?;
    }
    session.updated_at = enqueued_at;
    session.last_error = None;
    // The turn as the operator wrote it: its invoked skills spelled `/name`.
    let shown = operator_skills
        .iter()
        .map(|f| format!("/{}", f.name))
        .chain((!prompt.is_empty()).then(|| prompt.clone()))
        .collect::<Vec<_>>()
        .join(" ");
    session.runs.push(SessionRunRecord {
        managed_ownership_recorded: true,
        managed_owner: managed_owner.clone(),
        run_id: run_id.clone(),
        prompt: shown,
        transcript_path: transcript_path.clone(),
        started_at: enqueued_at,
        completed_at: None,
        status: None,
        total_tokens_in: 0,
        total_tokens_out: 0,
        total_tokens_cached: 0,
        duration_ms: 0,
        pid: None,
        error: None,
    });
    write_enqueued_session(global, scope, &session)?;

    enqueue_session_turn_request(
        global,
        scope,
        &session.session_id,
        SessionTurnRequest {
            project_notes,
            managed_ownership_recorded: true,
            managed_owner: managed_owner.clone(),
            version: SessionTurnRequest::VERSION,
            request_id,
            run_id: run_id.clone(),
            prompt,
            transcript_path,
            enqueued_at,
            compact: false,
            operator_skills,
        },
    )?;
    Ok(run_id)
}

/// Enqueue a compaction-only pseudo-turn. The worker will call
/// `rupu_agent::compact_messages` in-place instead of running a full agent
/// turn. Like `enqueue_turn_request` but sets `compact: true` and uses a
/// synthetic `"[compact]"` prompt.
fn enqueue_compact_request(global: &Path, session_id: &str) -> anyhow::Result<String> {
    let (mut session, scope) = read_session(global, session_id)?;
    ensure_active_scope(scope, "session compact")?;
    if reconcile_stale_session(&mut session) {
        write_session(global, scope, &session)?;
    }
    if session.status == SessionStatus::Stopped {
        anyhow::bail!("session {} is stopped", session.session_id);
    }

    let run_id = format!("run_{}", Ulid::new());
    // Fence admission before creating/reusing a worker or publishing a turn.
    // The durable intent remains unresolved if any later publication fails.
    let admission = begin_managed_session_turn(
        global,
        session_id,
        &run_id,
        "session_compaction",
        &session.transcripts_dir,
    )?;
    let managed_owner = admission.as_ref().map(|owner| owner.stamp().clone());
    // Held until the request is in the queue: a worker retiring meanwhile
    // either sees it or is gone before we pick a worker.
    let _worker_lease = acquire_worker_lease(global, scope, &session.session_id)?;
    let worker_pid = ensure_session_worker(global, &mut session, scope)?;

    let transcript_path = session.transcripts_dir.join(format!("{run_id}.jsonl"));
    let request_id = Ulid::new().to_string();
    let enqueued_at = Utc::now();
    if session.status != SessionStatus::Running {
        session.status = SessionStatus::Running;
        session.active_run_id = Some(run_id.clone());
        session.active_transcript_path = Some(transcript_path.clone());
        session.active_pid = Some(worker_pid);
        clear_session_live_usage(global, scope, &session.session_id)?;
    }
    session.updated_at = enqueued_at;
    session.last_error = None;
    session.runs.push(SessionRunRecord {
        managed_ownership_recorded: true,
        managed_owner: managed_owner.clone(),
        run_id: run_id.clone(),
        prompt: "[compact]".to_string(),
        transcript_path: transcript_path.clone(),
        started_at: enqueued_at,
        completed_at: None,
        status: None,
        total_tokens_in: 0,
        total_tokens_out: 0,
        total_tokens_cached: 0,
        duration_ms: 0,
        pid: None,
        error: None,
    });
    write_enqueued_session(global, scope, &session)?;

    enqueue_session_turn_request(
        global,
        scope,
        &session.session_id,
        SessionTurnRequest {
            project_notes: None,
            managed_ownership_recorded: true,
            managed_owner: managed_owner.clone(),
            version: SessionTurnRequest::VERSION,
            request_id,
            run_id: run_id.clone(),
            prompt: "[compact]".to_string(),
            transcript_path,
            enqueued_at,
            compact: true,
            operator_skills: Vec::new(),
        },
    )?;
    Ok(run_id)
}

/// An external CLI turn is deliberately unowned even when a warm worker was
/// originally started by the app. Only the sending command's context admits it.
fn begin_managed_session_turn(
    global: &Path,
    session_id: &str,
    run_id: &str,
    kind: &str,
    transcripts: &Path,
) -> anyhow::Result<Option<rupu_runtime::managed_work::OwnerGuard>> {
    let Some(context) = rupu_runtime::managed_work::Context::current()? else {
        return Ok(None);
    };
    anyhow::ensure!(
        context.global_dir == global.canonicalize()?,
        "managed turn context addresses another storage scope"
    );
    let mut guard = context.begin(kind, &format!("{session_id}/{run_id}"))?;
    guard.record_storage_root("sessions", &sessions_dir(global))?;
    guard.record_storage_root("transcripts", transcripts)?;
    Ok(Some(guard))
}

/// Unix mtime (secs) of the currently-running `rupu` binary, or `None` if it
/// can't be determined.
fn current_binary_mtime() -> Option<i64> {
    let exe = std::env::current_exe().ok()?;
    let modified = std::fs::metadata(exe).ok()?.modified().ok()?;
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(secs as i64)
}

/// Whether a running worker is stale — i.e. spawned by an older binary than the
/// one now on disk, so it would execute outdated code. A worker with no recorded
/// stamp (spawned before this stamping existed) is treated as stale so it gets
/// restarted once onto the current binary. If the current binary's mtime can't
/// be read, we keep the worker (don't churn on uncertainty).
fn worker_is_stale(binary_mtime: Option<i64>, worker_stamp: Option<i64>) -> bool {
    match (binary_mtime, worker_stamp) {
        (Some(now), Some(stamp)) => now > stamp,
        (Some(_), None) => true,
        _ => false,
    }
}

/// The session's [`SessionWorkerLease`]: who may pick, start or retire its
/// worker (see the lease's doc).
fn acquire_worker_lease(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
) -> anyhow::Result<SessionWorkerLease> {
    SessionWorkerLease::acquire(&session_dir(global, scope, session_id))
        .with_context(|| format!("lock the worker of session {session_id}"))
}

/// Copies the worker fields of the record as it is on disk now into
/// `session` (a snapshot read before the worker lease was taken).
fn refresh_worker_fields(
    global: &Path,
    scope: SessionScope,
    session: &mut SessionRecord,
) -> anyhow::Result<()> {
    let path = session_record_path(global, scope, &session.session_id);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let current = parse_session_record(&bytes)?;
    session.worker_pid = current.worker_pid;
    session.worker_binary_mtime = current.worker_binary_mtime;
    if session.status != SessionStatus::Running {
        session.active_pid = current.active_pid;
    }
    Ok(())
}

/// Why the session's worker is busy with a turn — so it must not be
/// replaced or released — or `None` when it is between turns: the session
/// isn't running, has no active run and its queue holds no claimed
/// (`.processing`) request.
fn worker_busy_reason(
    global: &Path,
    scope: SessionScope,
    session: &SessionRecord,
) -> anyhow::Result<Option<&'static str>> {
    if session.status == SessionStatus::Running {
        return Ok(Some("a turn is running"));
    }
    if session.active_run_id.is_some() {
        return Ok(Some("a turn is active"));
    }
    let queue = queue_contents(&session_turn_queue_dir(global, scope, &session.session_id))?;
    if queue.claimed {
        return Ok(Some("a claimed turn is being processed"));
    }
    Ok(None)
}

/// What a session's turn queue holds: requests not yet claimed (`.json`, or
/// a `.cancelled` tombstone a worker still has to project) and claimed ones
/// (`.processing`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct QueueContents {
    pending: bool,
    claimed: bool,
}

fn queue_contents(dir: &Path) -> anyhow::Result<QueueContents> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(QueueContents::default())
        }
        Err(error) => return Err(error.into()),
    };
    let mut contents = QueueContents::default();
    for entry in entries {
        let path = entry?.path();
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("json" | "cancelled") => contents.pending = true,
            Some("processing") => contents.claimed = true,
            _ => {}
        }
    }
    Ok(contents)
}

/// What [`ensure_session_worker`] does with the session's recorded worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerChoice {
    /// Hand the turn to this live worker.
    Reuse(u32),
    /// This live worker runs an older binary and is between turns: stop it
    /// and start one on the current binary.
    Replace(u32),
    /// No live worker: start one.
    Spawn,
}

fn choose_worker(
    global: &Path,
    scope: SessionScope,
    session: &SessionRecord,
    binary_mtime: Option<i64>,
) -> anyhow::Result<WorkerChoice> {
    // A recorded worker pid equal to our own is never a real worker — see
    // `terminate_pid`. Reject it here too, so we neither reuse ourselves as
    // the worker nor fall through into trying to terminate ourselves.
    let Some(pid) = session
        .worker_pid
        .filter(|pid| *pid != std::process::id() && pid_is_running(*pid))
    else {
        return Ok(WorkerChoice::Spawn);
    };
    if !worker_is_stale(binary_mtime, session.worker_binary_mtime) {
        return Ok(WorkerChoice::Reuse(pid));
    }
    // The `rupu` binary was updated since this worker spawned. Replace it
    // only between turns: killing it mid-turn loses that turn's work and
    // orphans its claim. A busy worker keeps serving; it retires itself once
    // idle (`run_worker`), and the next send starts a fresh one.
    if let Some(busy) = worker_busy_reason(global, scope, session)? {
        tracing::info!(
            pid,
            session_id = %session.session_id,
            reason = busy,
            "refresh deferred: worker busy"
        );
        return Ok(WorkerChoice::Reuse(pid));
    }
    Ok(WorkerChoice::Replace(pid))
}

fn ensure_session_worker(
    global: &Path,
    session: &mut SessionRecord,
    scope: SessionScope,
) -> anyhow::Result<u32> {
    // The caller holds the worker lease, so the recorded worker can't retire
    // under us from here on — but it may have retired since the caller read
    // the record: take the worker fields as they stand now.
    refresh_worker_fields(global, scope, session)?;
    match choose_worker(global, scope, session, current_binary_mtime())? {
        WorkerChoice::Reuse(pid) => return Ok(pid),
        WorkerChoice::Replace(pid) => {
            tracing::info!(
                pid,
                session_id = %session.session_id,
                "session worker is running an older binary; restarting onto the current build"
            );
            eprintln!("↻ restarting session worker onto the updated rupu binary");
            let _ = terminate_pid(pid);
        }
        WorkerChoice::Spawn => {}
    }
    session.worker_pid = None;
    if session.status != SessionStatus::Running {
        session.active_pid = None;
    }
    write_session(global, scope, session)?;

    // Detached (`rupu_runtime::spawn`): its own process group, so a Ctrl-C
    // at the terminal that started or attached to the session reaches only
    // the CLI, never the worker the session's later turns run on.
    let exe = std::env::current_exe()?;
    #[cfg(unix)]
    let approval_channel = crate::session_approval_channel::take_start()?;
    #[cfg(not(unix))]
    let has_approval_channel = false;
    #[cfg(unix)]
    let has_approval_channel = approval_channel.is_some();
    anyhow::ensure!(
        session.permission_mode != "ask" || has_approval_channel,
        "Ask session worker requires a fresh authenticated approval handoff"
    );
    let worker = RunArgv::SessionWorker(SessionWorker {
        session_id: session.session_id.clone(),
        approval_channel: has_approval_channel,
    });
    let mut spawn = SpawnSpec::new(exe, worker);
    #[cfg(unix)]
    if let Some(channel) = approval_channel {
        spawn.private_stdin = Some(Arc::new(std::os::fd::OwnedFd::from(channel)));
    }
    let pid = spawn_detached(spawn)
        .with_context(|| format!("spawn warm session worker for {}", session.session_id))?
        .pid;
    session.worker_pid = Some(pid);
    session.worker_binary_mtime = current_binary_mtime();
    session.updated_at = Utc::now();
    if session.status == SessionStatus::Running {
        session.active_pid = Some(pid);
    }
    write_session(global, scope, session)?;
    Ok(pid)
}

async fn attach(session_id: &str, view: Option<LiveViewMode>) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || attach_blocking(&global, &session_id, view))
        .await
        .map_err(|e| anyhow::anyhow!("session attach task failed: {e}"))?
}

fn attach_blocking(
    global: &Path,
    session_id: &str,
    view: Option<LiveViewMode>,
) -> anyhow::Result<()> {
    // Attaching to an operator-stopped session resumes it: flip it back to
    // Idle so the next turn spawns a fresh worker. `stop` set status=Stopped,
    // which `send`/`enqueue_turn_request` reject — without this, a stopped
    // session could only be replaced, never continued.
    {
        let (mut session, scope) = read_session(global, session_id)?;
        if matches!(scope, SessionScope::Active) && reactivate_stopped(&mut session) {
            write_session(global, scope, &session)?;
        }
    }
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    let cfg = paths::load_config_for_display(global, project_root.as_deref(), &pwd, true);
    let prefs = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, false, None, None, view);
    let view_mode = prefs.live_view;
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    if interactive {
        return attach_blocking_interactive(global, session_id, prefs, cfg.pricing);
    }
    let (mut session, scope) = read_session(global, session_id)?;
    ensure_active_scope(scope, "session attach")?;
    if reconcile_stale_session(&mut session) {
        write_session(global, scope, &session)?;
    }
    let mut transcript_path = session
        .active_transcript_path
        .clone()
        .or_else(|| session.last_transcript_path.clone())
        .ok_or_else(|| anyhow::anyhow!("session {} has no runs yet", session.session_id))?;
    let mut followed_run_id = session
        .active_run_id
        .clone()
        .or_else(|| session.last_run_id.clone());
    let mut tailer = crate::output::TranscriptTailer::new(&transcript_path);
    let mut printer = crate::output::LineStreamPrinter::new();
    let mut saw_header = false;
    let mut saw_any = false;
    let _raw_mode = RawModeGuard::new(interactive)?;
    if view_mode == LiveViewMode::Focused {
        render_session_attach_intro(&mut printer, &session);
    } else {
        render_attach_help_hint(&mut printer);
        if let Some(run_id) = followed_run_id.as_deref() {
            printer.sideband_event(
                crate::output::palette::Status::Working,
                "waiting for session output",
                Some(&crate::output::ids::compact_id(run_id)),
            );
        }
    }
    loop {
        let events = tailer.drain();
        for event in &events {
            render_pretty_transcript_event(
                &mut printer,
                event,
                &mut saw_header,
                view_mode,
                TranscriptPrettyContext::SessionAttached,
            );
            saw_any = true;
        }

        let (mut session, scope) = read_session(global, session_id)?;
        ensure_active_scope(scope, "session attach")?;
        if reconcile_stale_session(&mut session) {
            write_session(global, scope, &session)?;
        }
        let desired_run_id = session
            .active_run_id
            .clone()
            .or_else(|| session.last_run_id.clone());
        let desired_transcript_path = session
            .active_transcript_path
            .clone()
            .or_else(|| session.last_transcript_path.clone());
        if desired_run_id != followed_run_id {
            let final_events = tailer.drain();
            for event in &final_events {
                render_pretty_transcript_event(
                    &mut printer,
                    event,
                    &mut saw_header,
                    view_mode,
                    TranscriptPrettyContext::SessionAttached,
                );
                saw_any = true;
            }
            if let Some(next_path) = desired_transcript_path {
                transcript_path = next_path;
                followed_run_id = desired_run_id.clone();
                tailer = crate::output::TranscriptTailer::new(&transcript_path);
                saw_header = false;
                saw_any = false;
                if let Some(run_id) = desired_run_id.as_deref() {
                    printer.sideband_event(
                        crate::output::palette::Status::Working,
                        if view_mode == LiveViewMode::Focused {
                            "active run"
                        } else {
                            "following run"
                        },
                        Some(&crate::output::ids::compact_id(run_id)),
                    );
                }
            }
        }

        if interactive {
            match handle_attach_keypress(global, &session, &mut printer)? {
                AttachControl::Continue => {}
                AttachControl::Exit(kind) => {
                    printer.stop_ticker();
                    match kind {
                        AttachExit::Detach => printer.sideband_event(
                            crate::output::palette::Status::Awaiting,
                            "detached",
                            Some(&format!(
                                "re-attach with: rupu session attach {}",
                                session.session_id
                            )),
                        ),
                        AttachExit::Quit => printer.sideband_event(
                            crate::output::palette::Status::Skipped,
                            "viewer closed",
                            Some(&format!("session still available: {}", session.session_id)),
                        ),
                    }
                    return Ok(());
                }
            }
        }

        if !interactive && session.status != SessionStatus::Running {
            printer.stop_ticker();
            let final_events = tailer.drain();
            for event in &final_events {
                render_pretty_transcript_event(
                    &mut printer,
                    event,
                    &mut saw_header,
                    view_mode,
                    TranscriptPrettyContext::SessionAttached,
                );
                saw_any = true;
            }
            if !saw_any && transcript_path.exists() {
                let bytes = fs::read(&transcript_path)?;
                for line in bytes
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                {
                    let event: TranscriptEvent = serde_json::from_slice(line)?;
                    render_pretty_transcript_event(
                        &mut printer,
                        &event,
                        &mut saw_header,
                        view_mode,
                        TranscriptPrettyContext::SessionAttached,
                    );
                }
            }
            return Ok(());
        }

        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[derive(Debug, Clone)]
struct SessionViewLine {
    status: crate::output::palette::Status,
    text: String,
    continuation: bool,
}

#[derive(Debug, Clone)]
enum SessionEntry {
    Notice(SessionViewLine),
    UserPrompt {
        content: String,
        run_id: Option<String>,
        queued: bool,
    },
    Assistant {
        content: String,
        thinking: Option<String>,
        streaming: bool,
    },
    /// A standalone reasoning block (schema-v2 `Thinking` event) — not
    /// bundled with an `Assistant` entry's content. `text: None` means the
    /// block was redacted by the provider. `streaming` mirrors
    /// `Assistant.streaming`: `true` while accumulating `ThinkingDelta`
    /// chunks, flipped to `false` (and `text`/`provider` overwritten with
    /// the authoritative values) once the committed `Thinking` event lands.
    Thinking {
        text: Option<String>,
        provider: String,
        streaming: bool,
    },
    ToolCall {
        tool: String,
        input: serde_json::Value,
    },
    ToolResult {
        output: String,
        error: Option<String>,
        duration_ms: u64,
    },
    FileEdit {
        path: String,
        kind: FileEditKind,
        diff: String,
    },
    CommandRun {
        argv: Vec<String>,
        cwd: String,
        exit_code: i32,
    },
    ActionEmitted {
        kind: String,
        allowed: bool,
        applied: bool,
        reason: Option<String>,
    },
    ToolAudit {
        tool: String,
        declared: bool,
        granted: bool,
        blocked: bool,
        decision: Option<String>,
    },
    GateRequested {
        gate_id: String,
        prompt: String,
        decision: Option<String>,
        decided_by: Option<String>,
    },
    RunStart {
        run_id: String,
        workspace_id: String,
        mode: RunMode,
        started_at: DateTime<Utc>,
    },
    TurnStart,
    TurnEnd,
    Usage {
        provider: String,
        model: String,
        input_tokens: u32,
        output_tokens: u32,
        cached_tokens: u32,
    },
    RunComplete {
        status: RunStatus,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
        duration_ms: u64,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionActivity {
    Idle,
    Thinking,
    Typing,
    Tool { tool: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SessionLiveUsage {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cached_tokens: u64,
    #[serde(default)]
    output_tokens_estimated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionLiveUsageRecord {
    version: u32,
    session_id: String,
    run_id: String,
    updated_at: DateTime<Utc>,
    usage: SessionLiveUsage,
}

impl SessionLiveUsageRecord {
    const VERSION: u32 = 1;
}

#[derive(Debug, Clone)]
struct SessionLiveUsageWriterState {
    usage: SessionLiveUsage,
    streamed_chars: usize,
    last_persisted: SessionLiveUsage,
    last_written_at: Option<Instant>,
}

impl SessionLiveUsageWriterState {
    fn new(provider: &str, model: &str) -> Self {
        let usage = SessionLiveUsage {
            provider: Some(provider.to_string()),
            model: Some(model.to_string()),
            ..SessionLiveUsage::default()
        };
        Self {
            last_persisted: usage.clone(),
            usage,
            streamed_chars: 0,
            last_written_at: None,
        }
    }

    fn apply_event(&mut self, event: &StreamEvent) -> bool {
        match event {
            StreamEvent::TextDelta(chunk) => {
                if chunk.is_empty() {
                    return false;
                }
                self.streamed_chars += chunk.chars().count();
                if self.usage.output_tokens_estimated || self.usage.output_tokens == 0 {
                    let next = estimate_stream_output_tokens(self.streamed_chars);
                    if next == self.usage.output_tokens && self.usage.output_tokens_estimated {
                        return false;
                    }
                    self.usage.output_tokens = next;
                    self.usage.output_tokens_estimated = true;
                    return true;
                }
                false
            }
            StreamEvent::UsageSnapshot(usage) => {
                let next = SessionLiveUsage {
                    provider: self.usage.provider.clone(),
                    model: self.usage.model.clone(),
                    input_tokens: usage.input_tokens as u64,
                    output_tokens: usage.output_tokens as u64,
                    cached_tokens: usage.cached_tokens as u64,
                    output_tokens_estimated: false,
                };
                if self.usage == next {
                    return false;
                }
                self.usage = next;
                true
            }
            // Plan 2: reasoning deltas don't feed the live output-token estimate yet.
            StreamEvent::ToolUseStart { .. }
            | StreamEvent::InputJsonDelta(_)
            | StreamEvent::ReasoningDelta(_) => false,
        }
    }

    fn should_flush(&self, force: bool) -> bool {
        if self.usage == self.last_persisted {
            return false;
        }
        force
            || self
                .last_written_at
                .is_none_or(|timestamp| timestamp.elapsed() >= Duration::from_millis(80))
    }

    fn mark_persisted(&mut self) {
        self.last_persisted = self.usage.clone();
        self.last_written_at = Some(Instant::now());
    }
}

#[derive(Debug, Clone)]
struct CachedSessionRows {
    width: usize,
    view_mode: LiveViewMode,
    next_is_nested: bool,
    rows: Vec<String>,
}

#[derive(Debug)]
struct SessionHistorySegment {
    start_entry: usize,
    pager: TranscriptHistoryPager,
}

const INITIAL_SESSION_HISTORY_EVENTS: usize = 120;
const SESSION_HISTORY_BACKFILL_EVENTS: usize = 160;
const SESSION_HISTORY_BACKFILL_MARGIN_ROWS: usize = 24;

struct SessionInteractiveState {
    followed_run_id: Option<String>,
    transcript_path: PathBuf,
    tailer: crate::output::TranscriptTailer,
    entries: Vec<SessionEntry>,
    entry_row_cache: Vec<Option<CachedSessionRows>>,
    history_segments: Vec<SessionHistorySegment>,
    view_mode: LiveViewMode,
    viewport: ViewportState,
    prompt_active: bool,
    input_buffer: String,
    queued_prompts: VecDeque<(usize, String)>,
    activity: SessionActivity,
    current_run_started_at: Option<DateTime<Utc>>,
    /// Authoritative accumulator. Driven only by transcript `Event::Usage`
    /// entries via `push_transcript_event`. Reset on `RunStart`. Must not
    /// be touched by the on-disk live-usage sync, or the next Event::Usage
    /// double-counts on top of the streaming estimate.
    live_usage: SessionLiveUsage,
    /// Streaming overlay for the in-flight turn — read from the on-disk
    /// `live-usage.json` file (the worker's per-chunk estimate / partial
    /// snapshot). Combined additively with `live_usage` for display, then
    /// cleared when the turn's `Event::Usage` lands so we don't keep it
    /// stacking against the now-authoritative accumulator value.
    streaming_overlay: SessionLiveUsage,
    pricing: PricingConfig,
    completion: Option<CompletionState>,
    /// Cached `(complete_concerns, total_concerns)` for the header coverage
    /// indicator. `None` until the session's ledger exists (first turn) or
    /// when the agent declares no `concerns:`. Refreshed on a wall-clock
    /// throttle by `maybe_refresh_coverage` so the audit isn't re-run on
    /// every redraw tick.
    coverage_summary: Option<(usize, usize)>,
    /// Last time `maybe_refresh_coverage` ran the audit, for throttling.
    coverage_checked_at: Option<std::time::SystemTime>,
    /// Input-token count from the most recent completed turn (a single-turn
    /// prompt size, not a cumulative total). Used to render the context gauge
    /// against the session's effective input limit
    /// (`SessionRecord::effective_context_window`: the resolved, possibly
    /// learned, limit, else the agent pin). Updated each time a
    /// `TranscriptEvent::Usage` event is received; reset to 0 on `RunStart`.
    last_turn_input_tokens: u64,
}

#[derive(Clone, Debug)]
struct CompletionState {
    /// The prefix the user has typed after the leading `/`.
    query: String,
    /// Indices into `SLASH_COMMANDS` for the filtered candidate list.
    candidates: Vec<usize>,
    /// Currently highlighted index *within* `candidates`.
    index: usize,
    /// First visible row of the 8-row window when `candidates` exceeds it.
    scroll_offset: usize,
}

impl SessionInteractiveState {
    fn empty_history_builder(view_mode: LiveViewMode) -> Self {
        Self {
            followed_run_id: None,
            transcript_path: PathBuf::new(),
            tailer: crate::output::TranscriptTailer::with_offset(PathBuf::new(), 0),
            entries: Vec::new(),
            entry_row_cache: Vec::new(),
            history_segments: Vec::new(),
            view_mode,
            viewport: ViewportState::default(),
            prompt_active: false,
            input_buffer: String::new(),
            queued_prompts: VecDeque::new(),
            activity: SessionActivity::Idle,
            current_run_started_at: None,
            live_usage: SessionLiveUsage::default(),
            streaming_overlay: SessionLiveUsage::default(),
            pricing: PricingConfig::default(),
            completion: None,
            coverage_summary: None,
            coverage_checked_at: None,
            last_turn_input_tokens: 0,
        }
    }

    fn new(
        transcript_path: PathBuf,
        followed_run_id: Option<String>,
        view_mode: LiveViewMode,
    ) -> Self {
        let mut state = Self {
            followed_run_id,
            transcript_path: transcript_path.clone(),
            tailer: crate::output::TranscriptTailer::with_offset(transcript_path.clone(), 0),
            entries: Vec::new(),
            entry_row_cache: Vec::new(),
            history_segments: Vec::new(),
            view_mode,
            viewport: ViewportState::default(),
            prompt_active: false,
            input_buffer: String::new(),
            queued_prompts: VecDeque::new(),
            activity: SessionActivity::Idle,
            current_run_started_at: None,
            live_usage: SessionLiveUsage::default(),
            streaming_overlay: SessionLiveUsage::default(),
            pricing: PricingConfig::default(),
            completion: None,
            coverage_summary: None,
            coverage_checked_at: None,
            last_turn_input_tokens: 0,
        };
        state.follow_transcript(
            transcript_path,
            state.followed_run_id.clone(),
            INITIAL_SESSION_HISTORY_EVENTS,
        );
        state
    }

    fn push_line(&mut self, status: crate::output::palette::Status, text: impl Into<String>) {
        self.push_entry(SessionEntry::Notice(SessionViewLine {
            status,
            text: text.into(),
            continuation: false,
        }));
    }

    fn push_entry(&mut self, entry: SessionEntry) -> usize {
        if !self.entries.is_empty() {
            self.invalidate_entry(self.entries.len() - 1);
        }
        self.entries.push(entry);
        self.entry_row_cache.push(None);
        self.entries.len() - 1
    }

    fn invalidate_entry(&mut self, index: usize) {
        if let Some(slot) = self.entry_row_cache.get_mut(index) {
            *slot = None;
        }
    }

    fn follow_transcript(
        &mut self,
        transcript_path: PathBuf,
        followed_run_id: Option<String>,
        preload_events: usize,
    ) {
        self.followed_run_id = followed_run_id;
        self.transcript_path = transcript_path.clone();
        let mut pager = TranscriptHistoryPager::new(&transcript_path);
        let preload = pager.load_previous(preload_events);
        self.tailer = crate::output::TranscriptTailer::with_offset(
            transcript_path.clone(),
            pager.end_offset(),
        );
        self.history_segments.push(SessionHistorySegment {
            start_entry: self.entries.len(),
            pager,
        });
        for event in &preload {
            self.push_transcript_event(event);
        }
        let (started_at, live_usage) = rebuild_live_usage_from_transcript(&transcript_path);
        self.current_run_started_at = started_at;
        self.live_usage = live_usage;
        self.activity = SessionActivity::Idle;
    }

    fn insert_entries(&mut self, at: usize, new_entries: Vec<SessionEntry>) {
        if new_entries.is_empty() {
            return;
        }
        let inserted = new_entries.len();
        if at > 0 {
            self.invalidate_entry(at - 1);
        }
        let none_cache = std::iter::repeat_with(|| None).take(inserted);
        self.entries.splice(at..at, new_entries);
        self.entry_row_cache.splice(at..at, none_cache);
        for segment in &mut self.history_segments {
            if segment.start_entry > at {
                segment.start_entry += inserted;
            }
        }
    }

    fn maybe_load_older_history(&mut self) {
        if !self
            .viewport
            .is_near_top(SESSION_HISTORY_BACKFILL_MARGIN_ROWS)
        {
            return;
        }
        self.load_older_history_batch(SESSION_HISTORY_BACKFILL_EVENTS);
    }

    fn load_all_older_history(&mut self) {
        while self.load_older_history_batch(SESSION_HISTORY_BACKFILL_EVENTS) {}
    }

    fn load_older_history_batch(&mut self, batch_events: usize) -> bool {
        let Some(segment_index) = self
            .history_segments
            .iter()
            .position(|segment| !segment.pager.exhausted())
        else {
            return false;
        };

        let insert_at = self.history_segments[segment_index].start_entry;
        let events = {
            let segment = &mut self.history_segments[segment_index];
            segment.pager.load_previous(batch_events)
        };
        if events.is_empty() {
            return false;
        }

        let entries = build_session_history_entries(self.view_mode, &events);
        self.insert_entries(insert_at, entries);
        true
    }

    fn push_transcript_event(&mut self, event: &TranscriptEvent) {
        match event {
            TranscriptEvent::RunStart {
                run_id,
                workspace_id,
                mode,
                started_at,
                ..
            } => {
                self.activity = SessionActivity::Thinking;
                self.current_run_started_at = Some(*started_at);
                self.live_usage = SessionLiveUsage::default();
                self.streaming_overlay = SessionLiveUsage::default();
                self.push_entry(SessionEntry::RunStart {
                    run_id: run_id.clone(),
                    workspace_id: workspace_id.clone(),
                    mode: *mode,
                    started_at: *started_at,
                });
            }
            TranscriptEvent::TurnStart { .. } => {
                self.activity = SessionActivity::Thinking;
                self.push_entry(SessionEntry::TurnStart);
            }
            TranscriptEvent::AssistantDelta { content } => {
                self.push_assistant_delta(content);
            }
            TranscriptEvent::AssistantMessage { content, thinking } => {
                self.push_assistant_message(content, thinking.clone());
            }
            TranscriptEvent::ToolCall { tool, input, .. } => {
                self.activity = SessionActivity::Tool { tool: tool.clone() };
                self.push_entry(SessionEntry::ToolCall {
                    tool: tool.clone(),
                    input: input.clone(),
                });
            }
            TranscriptEvent::ToolResult {
                output,
                error,
                duration_ms,
                ..
            } => {
                self.activity = SessionActivity::Thinking;
                self.push_entry(SessionEntry::ToolResult {
                    output: output.clone(),
                    error: error.clone(),
                    duration_ms: *duration_ms,
                });
            }
            TranscriptEvent::FileEdit { path, kind, diff } => {
                self.activity = SessionActivity::Thinking;
                self.push_entry(SessionEntry::FileEdit {
                    path: path.clone(),
                    kind: *kind,
                    diff: diff.clone(),
                });
            }
            TranscriptEvent::CommandRun {
                argv,
                cwd,
                exit_code,
                ..
            } => {
                self.activity = SessionActivity::Thinking;
                self.push_entry(SessionEntry::CommandRun {
                    argv: argv.clone(),
                    cwd: cwd.clone(),
                    exit_code: *exit_code,
                });
            }
            TranscriptEvent::ActionEmitted {
                kind,
                allowed,
                applied,
                reason,
                ..
            } => {
                self.activity = SessionActivity::Thinking;
                self.push_entry(SessionEntry::ActionEmitted {
                    kind: kind.clone(),
                    allowed: *allowed,
                    applied: *applied,
                    reason: reason.clone(),
                });
            }
            TranscriptEvent::ToolAudit {
                tool,
                declared,
                granted,
                blocked,
                decision,
                ..
            } => {
                // Every call is audited; only a denial or an ungranted
                // `actions:` entry adds anything to the call's own row.
                if rupu_transcript::grant::tool_audit_notable(*blocked, *declared, *granted) {
                    self.push_entry(SessionEntry::ToolAudit {
                        tool: tool.clone(),
                        declared: *declared,
                        granted: *granted,
                        blocked: *blocked,
                        decision: decision.clone(),
                    });
                }
            }
            TranscriptEvent::ToolGrant {
                entries,
                narrowed,
                unavailable,
                ..
            } => {
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Active,
                        "tools",
                        &rupu_transcript::grant::tool_grant_line(entries, narrowed, unavailable),
                    ),
                );
            }
            TranscriptEvent::SkillIndex { skills } => {
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Active,
                        "skills",
                        &rupu_transcript::skills::skill_index_line(skills),
                    ),
                );
            }
            TranscriptEvent::Message {
                direction,
                kind,
                from,
                to,
                body,
                ..
            } => {
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Active,
                        "message",
                        &rupu_transcript::messages::message_line(
                            *direction,
                            kind,
                            from,
                            to.as_deref(),
                            body,
                        ),
                    ),
                );
            }
            TranscriptEvent::Injected {
                source,
                cadence,
                content,
                ..
            } => {
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Active,
                        "injected",
                        &rupu_transcript::messages::injected_line(source, cadence, content),
                    ),
                );
            }
            TranscriptEvent::SkillLoad {
                name,
                content_hash,
                via,
                ..
            } => {
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Active,
                        "skills",
                        &rupu_transcript::skills::skill_load_line(name, via, content_hash),
                    ),
                );
            }
            TranscriptEvent::GateRequested {
                gate_id,
                prompt,
                decision,
                decided_by,
            } => {
                self.activity = SessionActivity::Thinking;
                self.push_entry(SessionEntry::GateRequested {
                    gate_id: gate_id.clone(),
                    prompt: prompt.clone(),
                    decision: decision.clone(),
                    decided_by: decided_by.clone(),
                });
            }
            TranscriptEvent::TurnEnd { .. } => {
                self.activity = SessionActivity::Thinking;
                self.push_entry(SessionEntry::TurnEnd);
            }
            TranscriptEvent::Usage {
                provider,
                model,
                input_tokens,
                output_tokens,
                cached_tokens,
                purpose,
                ..
            } => {
                // Billed spend either way: a compaction summariser call
                // counts toward the session's usage too.
                self.live_usage.provider = Some(provider.clone());
                self.live_usage.model = Some(model.clone());
                self.live_usage.input_tokens += *input_tokens as u64;
                self.live_usage.output_tokens += *output_tokens as u64;
                self.live_usage.cached_tokens += *cached_tokens as u64;
                // A compaction call is not a turn: its input is the whole
                // pre-compaction history, so it must not drive the context
                // gauge, and it doesn't settle the in-flight turn's
                // streaming estimate either.
                if !is_compaction(purpose.as_deref()) {
                    // Track the most recent single-turn input size for the
                    // context gauge.
                    self.last_turn_input_tokens = *input_tokens as u64;
                    // Authoritative per-turn usage just landed. The on-disk
                    // streaming estimate for THIS turn is now redundant —
                    // zero the overlay so we don't keep displaying it on top
                    // of the value it was estimating.
                    self.streaming_overlay = SessionLiveUsage::default();
                }
                self.push_entry(SessionEntry::Usage {
                    provider: provider.clone(),
                    model: model.clone(),
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cached_tokens: *cached_tokens,
                });
            }
            TranscriptEvent::RunComplete {
                status,
                duration_ms,
                error,
                ..
            } => {
                self.activity = SessionActivity::Idle;
                self.current_run_started_at = None;
                // Snapshot the live usage triple at completion — gives us
                // authoritative in/out/cached for this run without relying
                // on the legacy `total_tokens` rollup field.
                let usage = self.live_usage.clone();
                self.push_entry(SessionEntry::RunComplete {
                    status: *status,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cached_tokens: usage.cached_tokens,
                    duration_ms: *duration_ms,
                    error: error.clone(),
                });
            }
            TranscriptEvent::NetFlow { flow } => {
                let ok = flow.status.is_some_and(|s| s < 400) && flow.error.is_none();
                let status = if ok {
                    crate::output::palette::Status::Complete
                } else {
                    crate::output::palette::Status::Failed
                };
                self.push_line(
                    status,
                    retained_session_event_line_raw(
                        status,
                        "net flow",
                        &format!(
                            "{} {}{}  ·  {}  ·  {}ms",
                            flow.method,
                            flow.host,
                            flow.path,
                            flow.status
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| "-".into()),
                            flow.duration_ms.unwrap_or(0),
                        ),
                    ),
                );
            }
            TranscriptEvent::Thinking { text, provider, .. } => {
                self.activity = SessionActivity::Thinking;
                self.push_thinking_entry(text.clone(), provider.clone());
            }
            TranscriptEvent::ThinkingDelta { content } => {
                self.push_thinking_delta(content);
            }
            TranscriptEvent::UserMessage { content } => {
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line(
                        crate::output::palette::Status::Active,
                        "prompt",
                        &truncate_single_line(content, 96),
                    ),
                );
            }
            TranscriptEvent::Seed {
                message_count,
                source_transcript,
                ..
            } => {
                let detail = match source_transcript {
                    Some(src) => format!(
                        "{message_count} prior messages seed this run  ·  from {}",
                        truncate_single_line(src, 48)
                    ),
                    None => format!("{message_count} prior messages seed this run"),
                };
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Active,
                        "seed",
                        &detail,
                    ),
                );
            }
            TranscriptEvent::Notice { kind, message } => {
                self.push_line(
                    crate::output::palette::Status::Awaiting,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Awaiting,
                        "notice",
                        &format!("{kind}  ·  {}", truncate_single_line(message, 96)),
                    ),
                );
            }
            TranscriptEvent::Compaction {
                seq,
                summarized_messages,
                backup_path,
                ..
            } => {
                self.push_line(
                    crate::output::palette::Status::Active,
                    retained_session_event_line_raw(
                        crate::output::palette::Status::Active,
                        "compaction",
                        &format!(
                            "seq {seq}  ·  summarized {summarized_messages} messages  ·  backup {backup_path}"
                        ),
                    ),
                );
            }
            TranscriptEvent::Outcome { .. }
            | TranscriptEvent::Recovery { .. }
            | TranscriptEvent::AssistantBlock { .. }
            | TranscriptEvent::ToolApproval { .. }
            | TranscriptEvent::Unknown { .. } => {
                if let Some((status, label, text)) =
                    crate::output::outcome_row::outcome_event_row(event)
                {
                    self.push_line(
                        status,
                        retained_session_event_line_raw(status, label, &text),
                    );
                }
            }
        }
    }

    fn push_user_prompt(
        &mut self,
        content: impl Into<String>,
        run_id: Option<String>,
        queued: bool,
    ) -> usize {
        self.push_entry(SessionEntry::UserPrompt {
            content: content.into(),
            run_id,
            queued,
        })
    }

    fn push_assistant_delta(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.activity = SessionActivity::Typing;
        let last_index = self.entries.len().checked_sub(1);
        match last_index.and_then(|index| self.entries.get_mut(index).map(|entry| (index, entry))) {
            Some((
                index,
                SessionEntry::Assistant {
                    content, streaming, ..
                },
            )) => {
                content.push_str(chunk);
                *streaming = true;
                self.invalidate_entry(index);
            }
            _ => {
                self.push_entry(SessionEntry::Assistant {
                    content: chunk.to_string(),
                    thinking: None,
                    streaming: true,
                });
            }
        }
    }

    fn push_assistant_message(&mut self, content: &str, thinking: Option<String>) {
        self.activity = SessionActivity::Thinking;
        if content.trim().is_empty() && thinking.is_none() {
            let last_index = self.last_mergeable_assistant_index();
            if let Some(index) = last_index {
                if let Some(SessionEntry::Assistant { streaming, .. }) = self.entries.get_mut(index)
                {
                    *streaming = false;
                }
                self.invalidate_entry(index);
            }
            return;
        }
        match self.last_mergeable_assistant_index() {
            Some(index) => match self.entries.get_mut(index) {
                Some(entry @ SessionEntry::Assistant { .. }) => {
                    let mut merged = false;
                    if let SessionEntry::Assistant {
                        content: existing,
                        thinking: existing_thinking,
                        streaming,
                    } = entry
                    {
                        if *streaming || existing.trim() == content.trim() {
                            *existing = content.to_string();
                            *existing_thinking = thinking.clone();
                            *streaming = false;
                            merged = true;
                        }
                    }
                    if merged {
                        self.invalidate_entry(index);
                    } else {
                        self.push_entry(SessionEntry::Assistant {
                            content: content.to_string(),
                            thinking,
                            streaming: false,
                        });
                    }
                }
                _ => {
                    self.push_entry(SessionEntry::Assistant {
                        content: content.to_string(),
                        thinking,
                        streaming: false,
                    });
                }
            },
            None => {
                self.push_entry(SessionEntry::Assistant {
                    content: content.to_string(),
                    thinking,
                    streaming: false,
                });
            }
        }
    }

    fn last_mergeable_assistant_index(&self) -> Option<usize> {
        for idx in (0..self.entries.len()).rev() {
            match self.entries.get(idx) {
                Some(SessionEntry::Usage { .. }) => continue,
                Some(SessionEntry::Assistant { .. }) => return Some(idx),
                _ => break,
            }
        }
        None
    }

    /// Live-typing counterpart of `push_assistant_delta`, for reasoning
    /// text: appends to a still-open (`streaming: true`) trailing
    /// `SessionEntry::Thinking`, or opens a new one if the tail entry isn't
    /// already one. The provider isn't known until the committed `Thinking`
    /// event lands, so it's left empty here and filled in by
    /// `push_thinking_entry`.
    fn push_thinking_delta(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.activity = SessionActivity::Thinking;
        let last_index = self.entries.len().checked_sub(1);
        match last_index.and_then(|index| self.entries.get_mut(index).map(|entry| (index, entry))) {
            Some((
                index,
                SessionEntry::Thinking {
                    text, streaming, ..
                },
            )) => {
                text.get_or_insert_with(String::new).push_str(chunk);
                *streaming = true;
                self.invalidate_entry(index);
            }
            _ => {
                self.push_entry(SessionEntry::Thinking {
                    text: Some(chunk.to_string()),
                    provider: String::new(),
                    streaming: true,
                });
            }
        }
    }

    /// Live-typing counterpart of `push_assistant_message`: finalizes the
    /// still-open `SessionEntry::Thinking` accumulated by
    /// `push_thinking_delta` (if any) in place — so the committed event
    /// REPLACES the delta-accumulated approximation rather than duplicating
    /// it — or pushes a fresh entry when there's nothing open to merge into
    /// (mirrors `push_assistant_message`'s streaming-or-content-match merge
    /// guard, so two back-to-back non-streaming `Thinking` blocks in the
    /// same turn don't collapse into one).
    fn push_thinking_entry(&mut self, text: Option<String>, provider: String) {
        match self.last_mergeable_thinking_index() {
            Some(index) => match self.entries.get_mut(index) {
                Some(SessionEntry::Thinking {
                    text: existing_text,
                    provider: existing_provider,
                    streaming,
                }) => {
                    let matches = match (existing_text.as_deref(), text.as_deref()) {
                        (Some(existing), Some(incoming)) => existing.trim() == incoming.trim(),
                        (None, None) => true,
                        _ => false,
                    };
                    if *streaming || matches {
                        *existing_text = text;
                        *existing_provider = provider;
                        *streaming = false;
                        self.invalidate_entry(index);
                    } else {
                        self.push_entry(SessionEntry::Thinking {
                            text,
                            provider,
                            streaming: false,
                        });
                    }
                }
                _ => unreachable!("last_mergeable_thinking_index only returns Thinking entries"),
            },
            None => {
                self.push_entry(SessionEntry::Thinking {
                    text,
                    provider,
                    streaming: false,
                });
            }
        }
    }

    fn last_mergeable_thinking_index(&self) -> Option<usize> {
        for idx in (0..self.entries.len()).rev() {
            match self.entries.get(idx) {
                Some(SessionEntry::Usage { .. }) => continue,
                Some(SessionEntry::Thinking { .. }) => return Some(idx),
                _ => break,
            }
        }
        None
    }

    fn enqueue_prompt(&mut self, entry_index: usize, run_id: String) -> usize {
        self.queued_prompts.push_back((entry_index, run_id));
        self.queued_prompts.len()
    }

    fn sync_runtime_status(&mut self, status: SessionStatus) {
        if status == SessionStatus::Running {
            if self.activity == SessionActivity::Idle {
                self.activity = SessionActivity::Thinking;
            }
        } else {
            self.activity = SessionActivity::Idle;
        }
    }

    /// Refresh the cached header coverage `(complete, total)` summary, at
    /// most once every `COVERAGE_REFRESH_INTERVAL`. Runs the audit off the
    /// session's ledger; clears the cache when the agent declares no
    /// `concerns:`. Cheap (a handful of small per-session JSONL files), but
    /// throttled so it never runs on the per-frame redraw path.
    fn maybe_refresh_coverage(&mut self, session: &SessionRecord) {
        if session.concerns.is_none() {
            self.coverage_summary = None;
            return;
        }
        let now = std::time::SystemTime::now();
        let due = self
            .coverage_checked_at
            .map(|prev| {
                now.duration_since(prev)
                    .map(|elapsed| elapsed >= COVERAGE_REFRESH_INTERVAL)
                    .unwrap_or(true)
            })
            .unwrap_or(true);
        if !due {
            return;
        }
        self.coverage_checked_at = Some(now);
        self.coverage_summary = session_coverage_summary(session);
    }

    fn sync_live_usage_from_record(
        &mut self,
        session: &SessionRecord,
        live_usage: Option<&SessionLiveUsageRecord>,
    ) {
        // The on-disk live-usage file holds the WORKER's per-turn
        // estimate / partial snapshot for the in-flight turn. Funnel it
        // into `streaming_overlay` only — never touch `live_usage`,
        // which is the authoritative accumulator driven by transcript
        // `Event::Usage` entries. See [streaming_overlay] field docs.
        if session.status != SessionStatus::Running {
            self.streaming_overlay = SessionLiveUsage::default();
            return;
        }
        if let Some(record) = live_usage
            .filter(|record| session.active_run_id.as_deref() == Some(record.run_id.as_str()))
        {
            self.streaming_overlay = record.usage.clone();
            // Provider/model on the accumulator are unset until the first
            // transcript Event::Usage; hydrate from the on-disk record so
            // the UI knows them during streaming.
            if self.live_usage.provider.is_none() {
                self.live_usage.provider = record.usage.provider.clone();
            }
            if self.live_usage.model.is_none() {
                self.live_usage.model = record.usage.model.clone();
            }
            return;
        }
        self.streaming_overlay = SessionLiveUsage::default();
        if self.live_usage.provider.is_none() {
            self.live_usage.provider = Some(session.provider_name.clone());
        }
        if self.live_usage.model.is_none() {
            self.live_usage.model = Some(session.model.clone());
        }
    }

    /// Combined view of `live_usage + streaming_overlay`. Use this for
    /// any user-facing token display during an active turn.
    fn display_usage(&self) -> SessionLiveUsage {
        SessionLiveUsage {
            provider: self
                .live_usage
                .provider
                .clone()
                .or_else(|| self.streaming_overlay.provider.clone()),
            model: self
                .live_usage
                .model
                .clone()
                .or_else(|| self.streaming_overlay.model.clone()),
            input_tokens: self.live_usage.input_tokens + self.streaming_overlay.input_tokens,
            output_tokens: self.live_usage.output_tokens + self.streaming_overlay.output_tokens,
            cached_tokens: self.live_usage.cached_tokens + self.streaming_overlay.cached_tokens,
            // If the overlay is non-zero, the output_tokens are an estimate
            // for the in-flight turn; mark the combined value accordingly.
            output_tokens_estimated: self.streaming_overlay.output_tokens > 0
                && self.streaming_overlay.output_tokens_estimated,
        }
    }

    fn has_dynamic_render_state(&self, status: SessionStatus) -> bool {
        status == SessionStatus::Running || self.prompt_active || !self.input_buffer.is_empty()
    }

    fn mark_user_prompt_sent(&mut self, entry_index: usize) {
        if let Some(SessionEntry::UserPrompt { queued, .. }) = self.entries.get_mut(entry_index) {
            *queued = false;
            self.invalidate_entry(entry_index);
        }
    }

    fn reconcile_queued_prompts(&mut self, session: &SessionRecord) {
        let mut remaining = VecDeque::new();
        while let Some((entry_index, run_id)) = self.queued_prompts.pop_front() {
            let started_or_finished = session.active_run_id.as_deref() == Some(run_id.as_str())
                || session.last_run_id.as_deref() == Some(run_id.as_str())
                || session
                    .runs
                    .iter()
                    .find(|run| run.run_id == run_id)
                    .is_some_and(|run| run.status.is_some() || run.completed_at.is_some());
            if started_or_finished {
                self.mark_user_prompt_sent(entry_index);
            } else {
                remaining.push_back((entry_index, run_id));
            }
        }
        self.queued_prompts = remaining;
    }

    fn render_cached_entry_rows(
        &mut self,
        session: &SessionRecord,
        index: usize,
        next_is_nested: bool,
        prefs: &UiPrefs,
        width: usize,
    ) -> &[String] {
        debug_assert_eq!(
            self.entries.len(),
            self.entry_row_cache.len(),
            "entry_row_cache must stay in lockstep with entries — \
             always mutate via push_entry/insert_entry, never bare \
             entries.push"
        );
        let dynamic_entry = matches!(
            self.entries.get(index),
            Some(SessionEntry::Assistant {
                streaming: true,
                ..
            })
        );
        let cache_valid = self
            .entry_row_cache
            .get(index)
            .and_then(|slot| slot.as_ref())
            .is_some_and(|cached| {
                !dynamic_entry
                    && cached.width == width
                    && cached.view_mode == self.view_mode
                    && cached.next_is_nested == next_is_nested
            });
        if !cache_valid {
            let dynamic_detail = dynamic_entry.then(|| session_live_typing_detail(session, self));
            let rows = render_session_entry_rows(
                &self.entries[index],
                next_is_nested,
                self.view_mode,
                prefs,
                width,
                dynamic_detail.as_deref(),
            );
            self.entry_row_cache[index] = Some(CachedSessionRows {
                width,
                view_mode: self.view_mode,
                next_is_nested,
                rows,
            });
        }
        &self.entry_row_cache[index]
            .as_ref()
            .expect("cache populated")
            .rows
    }
}

fn build_session_history_entries(
    view_mode: LiveViewMode,
    events: &[TranscriptEvent],
) -> Vec<SessionEntry> {
    let mut builder = SessionInteractiveState::empty_history_builder(view_mode);
    for event in events {
        builder.push_transcript_event(event);
    }
    builder.entries
}

fn rebuild_live_usage_from_transcript(path: &Path) -> (Option<DateTime<Utc>>, SessionLiveUsage) {
    let mut started_at = None;
    let mut usage = SessionLiveUsage::default();
    let Ok(iter) = JsonlReader::iter(path) else {
        return (None, usage);
    };
    for event in iter.flatten() {
        match event {
            TranscriptEvent::RunStart {
                provider,
                model,
                started_at: run_started_at,
                ..
            } => {
                started_at = Some(run_started_at);
                usage.provider = Some(provider);
                usage.model = Some(model);
            }
            TranscriptEvent::Usage {
                provider,
                model,
                input_tokens,
                output_tokens,
                cached_tokens,
                ..
            } => {
                usage.provider = Some(provider);
                usage.model = Some(model);
                usage.input_tokens += input_tokens as u64;
                usage.output_tokens += output_tokens as u64;
                usage.cached_tokens += cached_tokens as u64;
            }
            _ => {}
        }
    }
    (started_at, usage)
}

struct SessionScreenGuard;

impl SessionScreenGuard {
    fn enter() -> anyhow::Result<Self> {
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(Self)
    }
}

impl Drop for SessionScreenGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
    }
}

fn attach_blocking_interactive(
    global: &Path,
    session_id: &str,
    prefs: UiPrefs,
    pricing: PricingConfig,
) -> anyhow::Result<()> {
    let (mut session, scope) = read_session(global, session_id)?;
    ensure_active_scope(scope, "session attach")?;
    if reconcile_stale_session(&mut session) {
        write_session(global, scope, &session)?;
    }
    let transcript_path = session
        .active_transcript_path
        .clone()
        .or_else(|| session.last_transcript_path.clone())
        .ok_or_else(|| anyhow::anyhow!("session {} has no runs yet", session.session_id))?;
    let followed_run_id = session
        .active_run_id
        .clone()
        .or_else(|| session.last_run_id.clone());

    let outcome = {
        let _raw_mode = RawModeGuard::new(true)?;
        let _screen = SessionScreenGuard::enter()?;
        let mut state =
            SessionInteractiveState::new(transcript_path, followed_run_id, prefs.live_view);
        state.pricing = pricing;
        let mut last_rows: Vec<String> = Vec::new();

        loop {
            for event in state.tailer.drain() {
                state.push_transcript_event(&event);
            }

            let (mut session, scope) = read_session(global, session_id)?;
            ensure_active_scope(scope, "session attach")?;
            if reconcile_stale_session(&mut session) {
                write_session(global, scope, &session)?;
            }
            state.sync_runtime_status(session.status);
            let live_usage = read_session_live_usage(global, scope, session_id)?;
            state.sync_live_usage_from_record(&session, live_usage.as_ref());
            state.maybe_refresh_coverage(&session);

            state.reconcile_queued_prompts(&session);

            let desired_run_id = session
                .active_run_id
                .clone()
                .or_else(|| session.last_run_id.clone());
            let desired_transcript_path = session
                .active_transcript_path
                .clone()
                .or_else(|| session.last_transcript_path.clone());
            if desired_run_id != state.followed_run_id {
                for event in state.tailer.drain() {
                    state.push_transcript_event(&event);
                }
                if let Some(next_path) = desired_transcript_path {
                    state.follow_transcript(
                        next_path,
                        desired_run_id.clone(),
                        INITIAL_SESSION_HISTORY_EVENTS,
                    );
                }
            }

            let rows = build_session_screen_rows(&session, &mut state, &prefs);
            if rows != last_rows || state.has_dynamic_render_state(session.status) {
                render_session_screen_rows(&rows)?;
                last_rows = rows;
            }

            if event::poll(std::time::Duration::from_millis(100))? {
                match event::read()? {
                    CrosstermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                        match handle_session_live_keypress(
                            global, &session, &mut state, &prefs, key,
                        )? {
                            AttachControl::Continue => {}
                            AttachControl::Exit(AttachExit::Detach) => {
                                break AttachExit::Detach;
                            }
                            AttachControl::Exit(AttachExit::Quit) => {
                                break AttachExit::Quit;
                            }
                        }
                    }
                    CrosstermEvent::Resize(_, _) => {}
                    _ => {}
                }
            }
        }
    };

    let (session, _scope) = read_session(global, session_id)?;
    ensure_active_scope(_scope, "session attach")?;

    match outcome {
        AttachExit::Detach => {
            println!("session: {}", session.session_id);
            println!("attach: rupu session attach {}", session.session_id);
            if let Some(run_id) = session
                .active_run_id
                .as_deref()
                .or(session.last_run_id.as_deref())
            {
                println!("run: {}", crate::output::ids::compact_id(run_id));
            }
        }
        AttachExit::Quit => {
            println!("session still available: {}", session.session_id);
            println!("attach: rupu session attach {}", session.session_id);
        }
    }
    Ok(())
}

fn handle_session_live_keypress(
    global: &Path,
    session: &SessionRecord,
    state: &mut SessionInteractiveState,
    prefs: &UiPrefs,
    key: KeyEvent,
) -> anyhow::Result<AttachControl> {
    if state.prompt_active {
        // Slash-completion popup intercepts navigation keys when open.
        if state.completion.is_some() {
            match (key.code, key.modifiers) {
                (KeyCode::Tab, _) | (KeyCode::Down, _) => {
                    slash_completion_advance(state);
                    return Ok(AttachControl::Continue);
                }
                (KeyCode::Up, _) => {
                    slash_completion_retreat(state);
                    return Ok(AttachControl::Continue);
                }
                (KeyCode::Enter, _) => {
                    slash_completion_accept(state);
                    return Ok(AttachControl::Continue);
                }
                (KeyCode::Esc, _) => {
                    state.completion = None;
                    return Ok(AttachControl::Continue);
                }
                _ => {}
            }
        } else if matches!(key.code, KeyCode::Tab) {
            slash_completion_open(state);
            return Ok(AttachControl::Continue);
        }

        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => {
                let input = state.input_buffer.trim().to_string();
                state.prompt_active = false;
                state.input_buffer.clear();
                state.completion = None;
                if input.is_empty() {
                    return Ok(AttachControl::Continue);
                }
                return handle_session_live_input(global, session, state, prefs, input);
            }
            (KeyCode::Backspace, _) | (KeyCode::Delete, _) => {
                state.input_buffer.pop();
                if state.input_buffer.is_empty() {
                    state.prompt_active = false;
                }
                slash_completion_refilter(state);
                return Ok(AttachControl::Continue);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                state.input_buffer.clear();
                state.prompt_active = false;
                state.completion = None;
                return Ok(AttachControl::Continue);
            }
            (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                trim_last_prompt_word(&mut state.input_buffer);
                if state.input_buffer.is_empty() {
                    state.prompt_active = false;
                }
                slash_completion_refilter(state);
                return Ok(AttachControl::Continue);
            }
            (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                state.input_buffer.push(ch);
                slash_completion_refilter(state);
                return Ok(AttachControl::Continue);
            }
            _ => {}
        }
    }

    match (key.code, key.modifiers) {
        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT)
            if should_begin_session_prompt(ch, session.status) =>
        {
            state.prompt_active = true;
            state.input_buffer.push(ch);
            Ok(AttachControl::Continue)
        }
        (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
            state.view_mode = state.view_mode.toggled();
            rebuild_session_transcript_lines(state, prefs);
            Ok(AttachControl::Continue)
        }
        (KeyCode::Up, _) => {
            state.viewport.scroll_up(1);
            state.maybe_load_older_history();
            Ok(AttachControl::Continue)
        }
        (KeyCode::Down, _) => {
            state.viewport.scroll_down(1);
            Ok(AttachControl::Continue)
        }
        (KeyCode::PageUp, _) => {
            state.viewport.page_up();
            state.maybe_load_older_history();
            Ok(AttachControl::Continue)
        }
        (KeyCode::PageDown, _) => {
            state.viewport.page_down();
            Ok(AttachControl::Continue)
        }
        (KeyCode::Home, _) => {
            state.load_all_older_history();
            state.viewport.jump_top();
            Ok(AttachControl::Continue)
        }
        (KeyCode::End, _) => {
            state.viewport.jump_bottom();
            Ok(AttachControl::Continue)
        }
        (KeyCode::Char('d'), KeyModifiers::CONTROL)
        | (KeyCode::Char(']'), KeyModifiers::CONTROL) => {
            Ok(AttachControl::Exit(AttachExit::Detach))
        }
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => Ok(AttachControl::Exit(AttachExit::Quit)),
        (KeyCode::F(1), _) => {
            append_session_help_lines(state);
            Ok(AttachControl::Continue)
        }
        (KeyCode::Enter, _) => {
            if session.status == SessionStatus::Stopped {
                state.push_line(
                    crate::output::palette::Status::Failed,
                    "session stopped  ·  use `rupu session start` to create a new one",
                );
                return Ok(AttachControl::Continue);
            }
            state.prompt_active = true;
            Ok(AttachControl::Continue)
        }
        (KeyCode::Esc, _) => {
            if session.status == SessionStatus::Running {
                let detail = cancel_active_turn_in_place(global, &session.session_id)?
                    .unwrap_or_else(|| "no active turn".into());
                state.push_line(
                    crate::output::palette::Status::Awaiting,
                    format!(
                        "cancel requested  ·  {detail}  ·  press Enter once the session is idle to send the next prompt"
                    ),
                );
                return Ok(AttachControl::Continue);
            }
            Ok(AttachControl::Continue)
        }
        _ => Ok(AttachControl::Continue),
    }
}

fn rebuild_session_transcript_lines(_state: &mut SessionInteractiveState, _prefs: &UiPrefs) {}

fn handle_session_live_input(
    global: &Path,
    session: &SessionRecord,
    state: &mut SessionInteractiveState,
    prefs: &UiPrefs,
    input: String,
) -> anyhow::Result<AttachControl> {
    if let Some(command) = parse_attach_command(&input) {
        return execute_session_live_command(global, session, state, prefs, command);
    }
    if input.starts_with('/') && !input.starts_with("//") {
        state.push_line(
            crate::output::palette::Status::Failed,
            format!("unknown command  ·  {}", input.trim()),
        );
        return Ok(AttachControl::Continue);
    }
    let prompt = if let Some(escaped) = input.strip_prefix("//") {
        format!("/{escaped}")
    } else {
        input.clone()
    };
    let queued = session.status == SessionStatus::Running;
    let entry_index = state.push_user_prompt(prompt.clone(), None, queued);
    let run_id = launch_turn_detached(global, &session.session_id, prompt)?;
    if let Some(SessionEntry::UserPrompt {
        run_id: entry_run_id,
        ..
    }) = state.entries.get_mut(entry_index)
    {
        *entry_run_id = Some(run_id.clone());
    }
    if queued {
        let _position = state.enqueue_prompt(entry_index, run_id);
    }
    Ok(AttachControl::Continue)
}

fn execute_session_live_command(
    global: &Path,
    session: &SessionRecord,
    state: &mut SessionInteractiveState,
    prefs: &UiPrefs,
    command: AttachCommand,
) -> anyhow::Result<AttachControl> {
    match command {
        AttachCommand::Help => append_session_help_lines(state),
        AttachCommand::Status => append_session_status_lines(state, session),
        AttachCommand::History => append_session_history_lines(state, session),
        AttachCommand::Transcript => append_session_transcript_lines(state, session),
        AttachCommand::Runs => append_session_runs_lines(state, session),
        AttachCommand::Coverage => append_session_coverage_lines(state, session),
        AttachCommand::Cancel => {
            let detail = cancel_active_turn_in_place(global, &session.session_id)?
                .unwrap_or_else(|| "no active turn".into());
            state.push_line(
                crate::output::palette::Status::Awaiting,
                format!("cancel requested  ·  {detail}"),
            );
        }
        AttachCommand::Compact => {
            if session.status == SessionStatus::Running {
                state.push_line(
                    crate::output::palette::Status::Failed,
                    "compact unavailable  ·  cancel the active run first (/cancel)",
                );
            } else if session.effective_context_window().is_none() {
                state.push_line(
                    crate::output::palette::Status::Failed,
                    "compact unavailable  ·  this session's model limits are unknown and it has \
                     no contextWindowTokens; set it on the agent for new sessions, or use \
                     `rupu session compact <id> --window <n>`",
                );
            } else {
                let run_id = enqueue_compact_request(global, &session.session_id)?;
                state.push_line(
                    crate::output::palette::Status::Working,
                    format!(
                        "compacting context  ·  {}",
                        crate::output::ids::compact_id(&run_id)
                    ),
                );
            }
        }
        AttachCommand::Stop => {
            stop_session_in_place(global, &session.session_id)?;
            state.push_line(crate::output::palette::Status::Failed, "session stopped");
        }
        AttachCommand::Detach => return Ok(AttachControl::Exit(AttachExit::Detach)),
        AttachCommand::Quit => return Ok(AttachControl::Exit(AttachExit::Quit)),
        AttachCommand::Routed(ref routed) => {
            execute_routed_session_command(global, session, state, prefs, routed)?
        }
    }
    Ok(AttachControl::Continue)
}

fn build_session_screen_rows(
    session: &SessionRecord,
    state: &mut SessionInteractiveState,
    prefs: &UiPrefs,
) -> Vec<String> {
    let (width, height) = terminal::size().unwrap_or((100, 30));
    let width = width.max(40) as usize;
    let height = height.max(12) as usize;
    build_session_screen_rows_for_size(session, state, prefs, width, height)
}

fn build_session_screen_rows_for_size(
    session: &SessionRecord,
    state: &mut SessionInteractiveState,
    prefs: &UiPrefs,
    width: usize,
    height: usize,
) -> Vec<String> {
    let mut rows = vec![
        render_session_header_line(session, state, width),
        String::new(),
    ];

    let footer_reserved = 1usize;
    let completion_rows = render_session_completion_rows(state, width);
    let completion_reserved = completion_rows.len();
    let available_event_rows = height
        .saturating_sub(rows.len())
        .saturating_sub(footer_reserved)
        .saturating_sub(completion_reserved)
        .max(1);
    let event_rows = render_session_event_rows(session, state, prefs, width, available_event_rows);
    rows.extend(event_rows);
    while rows.len() < height.saturating_sub(footer_reserved + completion_reserved) {
        rows.push(String::new());
    }
    rows.extend(completion_rows);
    rows.push(render_session_prompt_line(session, state, width));
    rows.truncate(height);
    rows
}

/// Time-phase for the painted prompt caret. Toggles every ~530ms (matches
/// macOS NSTextView cadence). Source of liveness for the redraw loop: when
/// the phase flips, the prompt row text differs from `last_rows` and the
/// caller re-renders.
fn session_caret_visible() -> bool {
    let tick = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| (duration.as_millis() / 530) as u64)
        .unwrap_or(0);
    tick.is_multiple_of(2)
}

fn render_session_screen_rows(rows: &[String]) -> anyhow::Result<()> {
    let mut stdout = io::stdout();
    queue!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
    for (idx, row) in rows.iter().enumerate() {
        queue!(stdout, MoveTo(0, idx as u16), Print(row))?;
    }
    stdout.flush()?;
    Ok(())
}

fn render_session_header_line(
    session: &SessionRecord,
    state: &SessionInteractiveState,
    width: usize,
) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(
        &mut buf,
        &session_prompt_glyph(session.status).to_string(),
        session.status.ui_status().color(),
    );
    buf.push(' ');
    let _ = palette::write_bold_colored(
        &mut buf,
        &truncate_single_line(&session_header_label(session), 32),
        BRAND,
    );

    let mut parts = vec![
        session.status.as_str().to_string(),
        truncate_single_line(compact_model_name(&session.model), 24),
    ];
    if let Some(effort) = session_effort_detail(session) {
        parts.push(effort);
    }
    parts.push(session_session_totals_detail(session));
    if let Some(cost) = session_total_cost_detail(session, state) {
        parts.push(cost);
    }
    let queued_runs = session_pending_run_count(session);
    if queued_runs > 0 {
        parts.push(format!("queued {queued_runs}"));
    }
    if let Some((complete, total)) = state.coverage_summary {
        parts.push(format!("Cov {complete}/{total}"));
    }
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, &parts.join("  ·  "), DIM);

    // Context gauge: `  ·  ctx 52K/200K 26%` — only when window is known and
    // we have at least one completed turn's input-token count.
    if let Some(gauge) = session_context_gauge(session, state) {
        let window = session.effective_context_window().unwrap_or(1) as u64;
        let last_input = state.last_turn_input_tokens;
        let pct = (last_input * 100).saturating_div(window.max(1));
        let compact_at = session.effective_compact_at_percent();
        let color = context_gauge_color(pct, compact_at);
        let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
        let _ = palette::write_colored(&mut buf, &gauge, color);
    }

    truncate_ansi_line(&buf, width)
}

fn render_session_completion_rows(state: &SessionInteractiveState, width: usize) -> Vec<String> {
    let Some(c) = state.completion.as_ref() else {
        return Vec::new();
    };
    if c.candidates.is_empty() {
        return Vec::new();
    }

    let window = SLASH_COMPLETION_VISIBLE_ROWS;
    let visible_count = c.candidates.len().min(window);
    let start = c
        .scroll_offset
        .min(c.candidates.len().saturating_sub(visible_count));
    let end = (start + visible_count).min(c.candidates.len());
    let visible = &c.candidates[start..end];

    // Pad name column so descriptions align.
    let name_width = visible
        .iter()
        .map(|&idx| SLASH_COMMANDS[idx].name.len() + 1) // +1 for leading '/'
        .max()
        .unwrap_or(0);

    let mut rows = Vec::with_capacity(visible.len() + 1);
    for (vi, &cmd_idx) in visible.iter().enumerate() {
        let absolute_idx = start + vi;
        let cmd = &SLASH_COMMANDS[cmd_idx];
        let mut row = String::new();
        let marker = if absolute_idx == c.index {
            "▸ "
        } else {
            "  "
        };
        let _ = palette::write_colored(&mut row, marker, BRAND);
        let name = format!("/{}", cmd.name);
        let padded = format!("{name:<name_width$}");
        let _ = palette::write_colored(&mut row, &padded, BRAND);
        row.push_str("  ");
        let _ = palette::write_colored(&mut row, cmd.description, DIM);
        rows.push(truncate_ansi_line(&row, width));
    }

    let hidden = c.candidates.len() - end;
    if hidden > 0 {
        let mut row = String::new();
        let _ = palette::write_colored(&mut row, &format!("  ↓ +{hidden} more"), DIM);
        rows.push(truncate_ansi_line(&row, width));
    }

    rows
}

fn render_session_prompt_line(
    session: &SessionRecord,
    state: &SessionInteractiveState,
    width: usize,
) -> String {
    let mut buf = String::new();
    let prompt_status = session.status.ui_status();
    let _ = palette::write_bold_colored(
        &mut buf,
        &session_prompt_glyph(session.status).to_string(),
        prompt_status.color(),
    );
    buf.push(' ');
    let _ = palette::write_bold_colored(
        &mut buf,
        &truncate_single_line(&session.agent_name, 20),
        BRAND,
    );
    let _ = palette::write_colored(&mut buf, " > ", DIM);
    if !state.input_buffer.is_empty() {
        let _ = palette::write_colored(&mut buf, &state.input_buffer, DIM);
    }
    // Painted caret right after the input position. Half-block glyph in the
    // brand color, toggled every ~530ms by `session_caret_visible()`. The
    // attach loop redraws when row text changes, so the phase flip drives
    // the visible blink.
    if session_caret_visible() {
        let _ = palette::write_bold_colored(&mut buf, "▏", BRAND);
    } else {
        buf.push(' ');
    }
    if state.input_buffer.is_empty() {
        let queued_runs = session_pending_run_count(session);
        if queued_runs > 0 {
            let _ = palette::write_colored(&mut buf, &format!(" queued {queued_runs}"), DIM);
        }
    }
    truncate_ansi_line(&buf, width)
}

fn session_prompt_glyph(status: SessionStatus) -> char {
    match status {
        SessionStatus::Running => session_live_frame(),
        SessionStatus::Idle => '●',
        SessionStatus::Failed => '✗',
        SessionStatus::Stopped => '⏸',
    }
}

fn session_live_frame() -> char {
    const FRAMES: [char; 4] = ['◐', '◓', '◑', '◒'];
    let tick = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| (duration.as_millis() / 160) as usize)
        .unwrap_or(0);
    FRAMES[tick % FRAMES.len()]
}

fn session_live_elapsed(
    session: &SessionRecord,
    state: &SessionInteractiveState,
) -> Option<String> {
    let started_at = state.current_run_started_at.or_else(|| {
        let active_run_id = session.active_run_id.as_deref()?;
        session
            .runs
            .iter()
            .rev()
            .find(|run| run.run_id == active_run_id)
            .map(|run| run.started_at)
    })?;
    let seconds = (Utc::now() - started_at).num_seconds().max(0) as u64;
    Some(format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    ))
}

fn session_live_status_detail(session: &SessionRecord, state: &SessionInteractiveState) -> String {
    let label = match &state.activity {
        SessionActivity::Idle | SessionActivity::Thinking => "thinking".to_string(),
        SessionActivity::Typing => "typing".to_string(),
        SessionActivity::Tool { tool } => {
            format!("tool {}", truncate_single_line(tool, 18))
        }
    };
    session_live_status_detail_parts(Some(session), state, &label, true)
}

fn session_live_status_detail_parts(
    session: Option<&SessionRecord>,
    state: &SessionInteractiveState,
    label: &str,
    include_usage: bool,
) -> String {
    let mut detail = format!("{label} {}", session_live_frame());
    if let Some(elapsed) = session.and_then(|session| session_live_elapsed(session, state)) {
        detail.push_str("  ·  ");
        detail.push_str(&elapsed);
    }
    let usage = state.display_usage();
    if include_usage {
        let output_count = if usage.output_tokens_estimated {
            format!("~{}", format_token_compact(usage.output_tokens))
        } else {
            format_token_compact(usage.output_tokens)
        };
        detail.push_str("  ·  ");
        let _ = palette::write_colored(&mut detail, session_upload_indicator(), BRAND);
        detail.push_str(&format!("{} ", format_token_compact(usage.input_tokens)));
        let _ = palette::write_colored(&mut detail, session_download_indicator(), BRAND);
        detail.push_str(&format!("{output_count} "));
        let _ = palette::write_colored(&mut detail, session_cache_indicator(), BRAND);
        detail.push_str(&format_token_compact(usage.cached_tokens));
    }
    detail
}

fn session_live_typing_detail(session: &SessionRecord, state: &SessionInteractiveState) -> String {
    session_live_status_detail_parts(Some(session), state, "typing", true)
}

fn session_upload_indicator() -> &'static str {
    "⇡"
}

fn session_download_indicator() -> &'static str {
    "⇣"
}

fn session_cache_indicator() -> &'static str {
    "⟳"
}

fn estimate_stream_output_tokens(streamed_chars: usize) -> u64 {
    if streamed_chars == 0 {
        0
    } else {
        (streamed_chars as u64).div_ceil(4)
    }
}

fn should_begin_session_prompt(ch: char, status: SessionStatus) -> bool {
    if matches!(status, SessionStatus::Stopped) {
        return false;
    }
    !ch.is_control()
}

fn trim_last_prompt_word(buffer: &mut String) {
    while buffer.chars().last().is_some_and(|ch| ch.is_whitespace()) {
        buffer.pop();
    }
    while buffer.chars().last().is_some_and(|ch| !ch.is_whitespace()) {
        buffer.pop();
    }
}

fn render_session_event_rows(
    session: &SessionRecord,
    state: &mut SessionInteractiveState,
    prefs: &UiPrefs,
    width: usize,
    max_rows: usize,
) -> Vec<String> {
    state.maybe_load_older_history();
    let mut entry_counts = Vec::with_capacity(state.entries.len());
    let mut total_rows = 0usize;
    for index in 0..state.entries.len() {
        let next_is_nested = session_entry_is_nested(state.entries.get(index + 1));
        let count = state
            .render_cached_entry_rows(session, index, next_is_nested, prefs, width)
            .len();
        entry_counts.push(count);
        total_rows += count;
    }

    let synthetic_rows = render_synthetic_session_activity_rows(session, state, width);
    total_rows += synthetic_rows.len();
    let bounds = state.viewport.window(total_rows, max_rows);

    let mut rows = Vec::with_capacity(max_rows.min(total_rows));
    let mut cursor = 0usize;
    for (index, count) in entry_counts.into_iter().enumerate() {
        let next_cursor = cursor + count;
        if next_cursor <= bounds.start {
            cursor = next_cursor;
            continue;
        }
        if cursor >= bounds.end {
            break;
        }
        let next_is_nested = session_entry_is_nested(state.entries.get(index + 1));
        let rendered = state.render_cached_entry_rows(session, index, next_is_nested, prefs, width);
        let slice_start = bounds.start.saturating_sub(cursor).min(rendered.len());
        let slice_end = bounds.end.saturating_sub(cursor).min(rendered.len());
        rows.extend(rendered[slice_start..slice_end].iter().cloned());
        cursor = next_cursor;
    }

    if cursor < bounds.end && !synthetic_rows.is_empty() {
        let slice_start = bounds
            .start
            .saturating_sub(cursor)
            .min(synthetic_rows.len());
        let slice_end = bounds.end.saturating_sub(cursor).min(synthetic_rows.len());
        rows.extend(synthetic_rows[slice_start..slice_end].iter().cloned());
    }

    rows
}

fn render_synthetic_session_activity_rows(
    session: &SessionRecord,
    state: &SessionInteractiveState,
    width: usize,
) -> Vec<String> {
    if session.status != SessionStatus::Running {
        return Vec::new();
    }
    match &state.activity {
        SessionActivity::Thinking => render_role_header(
            "agent",
            crate::output::palette::Status::Working.color(),
            Some((
                crate::output::palette::Status::Working.glyph(),
                crate::output::palette::Status::Working.color(),
            )),
            Some(&session_live_status_detail(session, state)),
            width,
        ),
        SessionActivity::Idle | SessionActivity::Typing | SessionActivity::Tool { .. } => {
            Vec::new()
        }
    }
}

/// Unified visibility policy for a `thinking` block, shared by
/// `SessionEntry::Assistant`'s bundled `thinking` field and the standalone
/// `SessionEntry::Thinking` entry: `Focused` shows a single 96-char line;
/// `Compact` and `Full` show the full rendered body. Returns the
/// already-labeled first line (built via `retained_session_event_line` for
/// the plain-truncated Focused case, `retained_session_event_line_raw` for
/// the syntax-highlighted full-body case) plus any continuation lines,
/// which the caller wraps with its own framing (`render_role_body` for the
/// bundled case, `render_nested_event_rows`/`render_nested_body_lines` for
/// the standalone case).
fn thinking_line_and_body(
    text: &str,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) -> (String, Vec<String>) {
    use crate::output::palette::Status;
    match view_mode {
        LiveViewMode::Focused => (
            retained_session_event_line(
                Status::Active,
                "thinking",
                &truncate_single_line(text, 96),
            ),
            Vec::new(),
        ),
        LiveViewMode::Compact | LiveViewMode::Full => {
            let payload = render_payload(text, prefs);
            let mut lines = payload.rendered.lines();
            let first = lines.next().unwrap_or("");
            (
                retained_session_event_line_raw(Status::Active, "thinking", first),
                lines.map(str::to_string).collect(),
            )
        }
    }
}

fn render_session_entry_rows(
    entry: &SessionEntry,
    next_is_nested: bool,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
    width: usize,
    live_detail: Option<&str>,
) -> Vec<String> {
    use crate::output::palette::Status;

    match entry {
        SessionEntry::Notice(line) => render_notice_rows(line, width),
        SessionEntry::UserPrompt {
            content, queued, ..
        } => {
            let normalized = sanitize_terminal_text(content);
            let mut rows = render_role_header(
                "you",
                BRAND,
                Some(('▸', BRAND)),
                if *queued { Some("queued") } else { None },
                width,
            );
            rows.extend(render_role_body(
                &normalized
                    .split('\n')
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                BRAND,
                width,
            ));
            rows
        }
        SessionEntry::Assistant {
            content,
            thinking,
            streaming,
        } => {
            let streaming_detail = if *streaming { live_detail } else { None };
            let role_color = if *streaming {
                Status::Working.color()
            } else {
                Status::Active.color()
            };
            let role_glyph = if *streaming {
                Status::Working.glyph()
            } else {
                Status::Active.glyph()
            };
            let mut rows = render_role_header(
                "agent",
                role_color,
                Some((role_glyph, role_color)),
                streaming_detail,
                width,
            );
            if let Some(thinking) = thinking.as_deref().filter(|value| !value.trim().is_empty()) {
                let (first, rest) = thinking_line_and_body(thinking, view_mode, prefs);
                let mut body = vec![first];
                body.extend(rest);
                rows.extend(render_role_body(&body, role_color, width));
            }
            if !content.trim().is_empty() {
                let payload = render_assistant_content(content.trim(), prefs);
                let body_lines = match view_mode {
                    LiveViewMode::Focused => preview_rendered_lines(&payload.rendered, 4),
                    LiveViewMode::Compact | LiveViewMode::Full => payload
                        .rendered
                        .lines()
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                };
                rows.extend(render_role_body(&body_lines, role_color, width));
            }
            rows
        }
        SessionEntry::Thinking { text, provider, .. } => {
            match text.as_deref().filter(|t| !t.trim().is_empty()) {
                None => render_nested_event_rows(
                    next_is_nested,
                    Status::Active,
                    retained_session_event_line(
                        Status::Active,
                        "thinking",
                        &format!("[redacted reasoning · {provider}]"),
                    ),
                    width,
                ),
                Some(t) => {
                    let (first, rest) = thinking_line_and_body(t, view_mode, prefs);
                    let mut rows =
                        render_nested_event_rows(next_is_nested, Status::Active, first, width);
                    rows.extend(render_nested_body_lines(next_is_nested, &rest, width));
                    rows
                }
            }
        }
        SessionEntry::ToolCall { tool, input } => {
            let mut rows = render_nested_event_rows(
                next_is_nested,
                Status::Working,
                retained_session_event_line(
                    Status::Working,
                    &format!("tool {tool}"),
                    &transcript_tool_summary(tool, input),
                ),
                width,
            );
            match view_mode {
                LiveViewMode::Focused => {}
                LiveViewMode::Compact => {
                    if let Some(rendered) = render_tool_input(tool, input, prefs) {
                        rows.extend(render_nested_body_lines(
                            next_is_nested,
                            &preview_rendered_lines(&rendered, 5),
                            width,
                        ));
                    }
                }
                LiveViewMode::Full => {
                    if let Some(rendered) = render_tool_input(tool, input, prefs) {
                        rows.extend(render_nested_body_lines(
                            next_is_nested,
                            &rendered.lines().map(str::to_string).collect::<Vec<_>>(),
                            width,
                        ));
                    }
                }
            }
            rows
        }
        SessionEntry::ToolResult {
            output,
            error,
            duration_ms,
        } => {
            let status = if error.is_some() {
                Status::Failed
            } else {
                Status::Complete
            };
            let label = if error.is_some() {
                "tool error"
            } else {
                "tool result"
            };
            let raw = error.as_deref().unwrap_or(output.as_str());
            let payload = render_payload(raw, prefs);
            let mut rows = render_nested_event_rows(
                next_is_nested,
                status,
                retained_session_event_line(
                    status,
                    label,
                    &session_payload_summary(&payload, *duration_ms),
                ),
                width,
            );
            match view_mode {
                LiveViewMode::Focused => {}
                LiveViewMode::Compact => {
                    if error.is_some() {
                        rows.extend(render_nested_body_lines(
                            next_is_nested,
                            &render_payload_preview_lines(&payload, 3),
                            width,
                        ));
                    }
                }
                LiveViewMode::Full => {
                    rows.extend(render_nested_body_lines(
                        next_is_nested,
                        &session_rich_payload_lines(&payload),
                        width,
                    ));
                }
            }
            rows
        }
        SessionEntry::FileEdit { path, kind, diff } => {
            let payload = render_payload(diff, prefs);
            let mut rows = render_nested_event_rows(
                next_is_nested,
                Status::Complete,
                retained_session_event_line(
                    Status::Complete,
                    "file edit",
                    &format!(
                        "{} {}  ·  {}",
                        format!("{kind:?}").to_lowercase(),
                        path,
                        payload.headline
                    ),
                ),
                width,
            );
            match view_mode {
                LiveViewMode::Focused => {}
                LiveViewMode::Compact => rows.extend(render_nested_body_lines(
                    next_is_nested,
                    &render_payload_preview_lines(&payload, 8),
                    width,
                )),
                LiveViewMode::Full => rows.extend(render_nested_body_lines(
                    next_is_nested,
                    &session_rich_payload_lines(&payload),
                    width,
                )),
            }
            rows
        }
        SessionEntry::CommandRun {
            argv,
            cwd,
            exit_code,
        } => render_nested_event_rows(
            next_is_nested,
            if *exit_code == 0 {
                Status::Complete
            } else {
                Status::Failed
            },
            retained_session_event_line(
                if *exit_code == 0 {
                    Status::Complete
                } else {
                    Status::Failed
                },
                "command",
                &format!(
                    "{}  ·  cwd {}  ·  exit {}",
                    truncate_single_line(&argv.join(" "), 64),
                    truncate_single_line(cwd, 24),
                    exit_code
                ),
            ),
            width,
        ),
        SessionEntry::ActionEmitted {
            kind,
            allowed,
            applied,
            reason,
        } => {
            let status = if *applied {
                Status::Complete
            } else if *allowed {
                Status::Awaiting
            } else {
                Status::Failed
            };
            let mut detail = format!("action  ·  {kind}  ·  allowed={allowed} applied={applied}");
            if let Some(reason) = reason.as_deref().filter(|value| !value.trim().is_empty()) {
                detail.push_str("  ·  ");
                detail.push_str(&truncate_single_line(reason, 64));
            }
            render_nested_event_rows(
                next_is_nested,
                status,
                retained_session_event_line_raw(status, "action", &detail),
                width,
            )
        }
        SessionEntry::ToolAudit {
            tool,
            declared,
            granted,
            blocked,
            decision,
        } => {
            let status = if *blocked {
                Status::Failed
            } else {
                Status::Complete
            };
            let detail = rupu_transcript::grant::tool_audit_detail(
                tool,
                *declared,
                *granted,
                *blocked,
                decision.as_deref(),
            );
            render_nested_event_rows(
                next_is_nested,
                status,
                retained_session_event_line_raw(status, "tool audit", &detail),
                width,
            )
        }
        SessionEntry::GateRequested {
            gate_id,
            prompt,
            decision,
            decided_by,
        } => {
            let mut detail = format!(
                "approval gate  ·  {gate_id}  ·  {}",
                truncate_single_line(prompt, 72)
            );
            if let Some(decision) = decision.as_deref() {
                detail.push_str(&format!("  ·  decision {decision}"));
            }
            if let Some(decided_by) = decided_by.as_deref() {
                detail.push_str(&format!("  ·  by {decided_by}"));
            }
            render_nested_event_rows(
                next_is_nested,
                Status::Awaiting,
                retained_session_event_line_raw(Status::Awaiting, "approval gate", &detail),
                width,
            )
        }
        SessionEntry::RunStart {
            run_id,
            workspace_id,
            mode,
            started_at,
        } => {
            if view_mode != LiveViewMode::Full {
                return Vec::new();
            }
            render_notice_rows(
                &SessionViewLine {
                    status: Status::Active,
                    text: retained_session_event_line(
                        Status::Active,
                        "run started",
                        &format!(
                            "{}  ·  workspace {}  ·  mode {}  ·  {}",
                            crate::output::ids::compact_id(run_id),
                            workspace_id,
                            format!("{mode:?}").to_lowercase(),
                            started_at.format("%Y-%m-%d %H:%M:%S UTC")
                        ),
                    ),
                    continuation: false,
                },
                width,
            )
        }
        SessionEntry::TurnStart | SessionEntry::TurnEnd => Vec::new(),
        SessionEntry::Usage {
            provider,
            model,
            input_tokens,
            output_tokens,
            cached_tokens,
        } => {
            if view_mode == LiveViewMode::Focused {
                return Vec::new();
            }
            render_notice_rows(
                &SessionViewLine {
                    status: Status::Active,
                    text: retained_session_event_line_raw(
                        Status::Active,
                        "usage",
                        &format!(
                            "{provider} · {model}  ·  in {input_tokens} out {output_tokens} cached {cached_tokens}"
                        ),
                    ),
                    continuation: false,
                },
                width,
            )
        }
        SessionEntry::RunComplete {
            status,
            input_tokens,
            output_tokens,
            cached_tokens,
            duration_ms,
            error,
        } => {
            let status_color = match status {
                RunStatus::Ok => Status::Complete,
                RunStatus::Error | RunStatus::Aborted => Status::Failed,
            };
            let mut detail = format!(
                "status {}  ·  {}ms  ·  ",
                format!("{status:?}").to_lowercase(),
                duration_ms
            );
            let _ = palette::write_colored(&mut detail, session_upload_indicator(), BRAND);
            detail.push_str(&format!(" {}  ", format_token_count(*input_tokens)));
            let _ = palette::write_colored(&mut detail, session_download_indicator(), BRAND);
            detail.push_str(&format!(" {}  ", format_token_count(*output_tokens)));
            let _ = palette::write_colored(&mut detail, session_cache_indicator(), BRAND);
            detail.push_str(&format!(" {}", format_token_count(*cached_tokens)));
            if let Some(error) = error.as_deref().filter(|value| !value.trim().is_empty()) {
                detail.push_str("  ·  ");
                detail.push_str(&truncate_single_line(error, 72));
            }
            render_notice_rows(
                &SessionViewLine {
                    status: status_color,
                    text: retained_session_event_line_raw(status_color, "run complete", &detail),
                    continuation: false,
                },
                width,
            )
        }
    }
}

fn render_role_header(
    label: &str,
    color: owo_colors::Rgb,
    glyph: Option<(char, owo_colors::Rgb)>,
    detail: Option<&str>,
    width: usize,
) -> Vec<String> {
    let mut header = String::new();
    if let Some((ch, glyph_color)) = glyph {
        let _ = palette::write_bold_colored(&mut header, &ch.to_string(), glyph_color);
        header.push(' ');
        header.push(' ');
    }
    let _ = palette::write_bold_colored(&mut header, label, color);
    if let Some(detail) = detail {
        let _ = palette::write_colored(&mut header, "  ·  ", DIM);
        let _ = palette::write_colored(&mut header, detail, DIM);
    }
    vec![truncate_ansi_line(&header, width)]
}

fn render_role_body(lines: &[String], color: owo_colors::Rgb, width: usize) -> Vec<String> {
    let mut prefix = String::new();
    let _ = palette::write_colored(&mut prefix, "│", color);
    prefix.push(' ');
    let mut rows = Vec::new();
    for line in lines {
        rows.extend(wrap_prefixed_lines(line, &prefix, &prefix, width));
    }
    rows
}

fn render_notice_rows(line: &SessionViewLine, width: usize) -> Vec<String> {
    let prefix = if line.continuation {
        "  ".to_string()
    } else {
        let mut value = String::new();
        let _ = palette::write_bold_colored(
            &mut value,
            &line.status.glyph().to_string(),
            line.status.color(),
        );
        value.push(' ');
        value
    };
    wrap_prefixed_lines(&line.text, &prefix, "  ", width)
}

fn render_indented_body_lines(lines: &[String], width: usize, prefix: &str) -> Vec<String> {
    let mut rows = Vec::new();
    for line in lines {
        rows.extend(wrap_prefixed_lines(line, prefix, prefix, width));
    }
    rows
}

fn render_nested_event_rows(
    next_is_nested: bool,
    status: crate::output::palette::Status,
    text: String,
    width: usize,
) -> Vec<String> {
    let (first_prefix, continuation_prefix) = nested_prefixes(next_is_nested);
    let mut prefix = String::new();
    prefix.push_str(&first_prefix);
    let _ = palette::write_bold_colored(&mut prefix, &status.glyph().to_string(), status.color());
    prefix.push(' ');
    wrap_prefixed_lines(&text, &prefix, &continuation_prefix, width)
}

fn render_nested_body_lines(next_is_nested: bool, lines: &[String], width: usize) -> Vec<String> {
    let (_, continuation_prefix) = nested_prefixes(next_is_nested);
    render_indented_body_lines(lines, width, &continuation_prefix)
}

fn nested_prefixes(next_is_nested: bool) -> (String, String) {
    if next_is_nested {
        ("  ├─ ".to_string(), "  │  ".to_string())
    } else {
        ("  └─ ".to_string(), "     ".to_string())
    }
}

fn session_entry_is_nested(entry: Option<&SessionEntry>) -> bool {
    matches!(
        entry,
        Some(
            SessionEntry::ToolCall { .. }
                | SessionEntry::ToolResult { .. }
                | SessionEntry::FileEdit { .. }
                | SessionEntry::CommandRun { .. }
                | SessionEntry::ActionEmitted { .. }
                | SessionEntry::ToolAudit { .. }
                | SessionEntry::GateRequested { .. }
                | SessionEntry::Thinking { .. }
        )
    )
}

fn wrap_prefixed_lines(
    text: &str,
    first_prefix: &str,
    continuation_prefix: &str,
    width: usize,
) -> Vec<String> {
    let content_width = width.saturating_sub(visible_len(first_prefix)).max(1);
    let wrapped = wrap_block_with_ansi(text, content_width);
    let mut rows = Vec::new();
    for (idx, segment) in wrapped.into_iter().enumerate() {
        rows.push(format!(
            "{}{}",
            if idx == 0 {
                first_prefix
            } else {
                continuation_prefix
            },
            segment
        ));
    }
    rows
}

fn preview_rendered_lines(rendered: &str, max_lines: usize) -> Vec<String> {
    let max_lines = max_lines.max(1);
    let all_lines = rendered.lines().map(str::to_string).collect::<Vec<_>>();
    if all_lines.is_empty() {
        return Vec::new();
    }
    let total = all_lines.len();
    let shown = total.min(max_lines);
    let mut out = all_lines.into_iter().take(shown).collect::<Vec<_>>();
    if total > shown {
        let hidden = total - shown;
        let mut trailer = String::new();
        let _ = palette::write_colored(&mut trailer, &format!("… +{hidden} more line(s)"), DIM);
        out.push(trailer);
    }
    out
}

fn execute_routed_session_command(
    _global: &Path,
    session: &SessionRecord,
    state: &mut SessionInteractiveState,
    prefs: &UiPrefs,
    command: &RoutedAttachCommand,
) -> anyhow::Result<()> {
    let mut argv = vec![command.root.clone()];
    argv.extend(command.args.clone());
    resolve_inline_session_aliases(session, state, &mut argv);
    if command_supports_view(&argv) && !argv.iter().any(|value| value == "--view") {
        argv.push("--view".into());
        argv.push(state.view_mode.as_str().into());
    }
    if !argv.iter().any(|value| value == "--no-pager") {
        argv.push("--no-pager".into());
    }
    if !prefs.use_color() && !argv.iter().any(|value| value == "--no-color") {
        argv.push("--no-color".into());
    }

    state.push_line(
        crate::output::palette::Status::Active,
        retained_session_event_line(
            crate::output::palette::Status::Active,
            "command",
            &format!("/{}", command.display),
        ),
    );

    let output = Command::new(std::env::current_exe()?)
        .args(&argv)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("run inline session command")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let status = if output.status.success() {
        crate::output::palette::Status::Complete
    } else {
        crate::output::palette::Status::Failed
    };

    for line in stdout.lines() {
        // Must go through push_entry so entry_row_cache stays the same
        // length as entries — render_cached_entry_rows indexes the cache
        // directly and panics if it's shorter than entries.
        state.push_entry(SessionEntry::Notice(SessionViewLine {
            status,
            text: line.to_string(),
            continuation: true,
        }));
    }
    for line in stderr.lines() {
        state.push_entry(SessionEntry::Notice(SessionViewLine {
            status: crate::output::palette::Status::Failed,
            text: line.to_string(),
            continuation: true,
        }));
    }
    if stdout.is_empty() && stderr.is_empty() {
        state.push_line(status, "command completed");
    }
    Ok(())
}

fn resolve_inline_session_aliases(
    session: &SessionRecord,
    state: &SessionInteractiveState,
    argv: &mut Vec<String>,
) {
    if argv.is_empty() {
        return;
    }
    match argv[0].as_str() {
        "session"
            if argv.get(1).is_some_and(|value| value == "show")
                && (argv.get(2).is_none()
                    || argv.get(2).is_some_and(|value| value == "current")) =>
        {
            if argv.get(2).is_some() {
                argv[2] = session.session_id.clone();
            } else {
                argv.push(session.session_id.clone());
            }
        }
        "transcript" if argv.get(1).is_some_and(|value| value == "show") => {
            if let Some(run_id) = inline_session_run_alias(session, state, argv.get(2)) {
                if argv.get(2).is_some() {
                    argv[2] = run_id;
                } else {
                    argv.push(run_id);
                }
            }
        }
        "workflow" if argv.get(1).is_some_and(|value| value == "show-run") => {
            if let Some(run_id) = inline_session_run_alias(session, state, argv.get(2)) {
                if argv.get(2).is_some() {
                    argv[2] = run_id;
                } else {
                    argv.push(run_id);
                }
            }
        }
        _ => {}
    }
}

fn inline_session_run_alias(
    session: &SessionRecord,
    state: &SessionInteractiveState,
    value: Option<&String>,
) -> Option<String> {
    let run_id = session
        .active_run_id
        .as_ref()
        .or(state.followed_run_id.as_ref())
        .or(session.last_run_id.as_ref())?;
    match value.map(|value| value.as_str()) {
        None | Some("current") | Some("last") => Some(run_id.clone()),
        Some(_) => None,
    }
}

fn command_supports_view(argv: &[String]) -> bool {
    matches!(
        argv,
        [root, sub, ..]
            if ((root == "transcript" || root == "session") && sub == "show")
                || (root == "workflow" && (sub == "show" || sub == "show-run"))
    )
}

fn transcript_event_lines(
    event: &TranscriptEvent,
    view_mode: LiveViewMode,
    prefs: &UiPrefs,
) -> Vec<SessionViewLine> {
    use crate::output::palette::Status;
    match event {
        TranscriptEvent::RunStart {
            run_id,
            workspace_id,
            mode,
            started_at,
            ..
        } => {
            if view_mode == LiveViewMode::Compact {
                return Vec::new();
            }
            vec![SessionViewLine {
                status: Status::Active,
                text: retained_session_event_line(
                    Status::Active,
                    "run started",
                    &format!(
                        "{}  ·  workspace {}  ·  mode {}  ·  {}",
                        crate::output::ids::compact_id(run_id),
                        workspace_id,
                        format!("{mode:?}").to_lowercase(),
                        started_at.format("%Y-%m-%d %H:%M:%S UTC")
                    ),
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::AssistantDelta { .. } => Vec::new(),
        TranscriptEvent::TurnStart { turn_idx } => {
            if view_mode == LiveViewMode::Compact {
                return Vec::new();
            }
            vec![SessionViewLine {
                status: Status::Working,
                text: retained_session_event_line(
                    Status::Working,
                    &format!("turn {turn_idx}"),
                    "assistant turn started",
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::AssistantMessage { content, thinking } => {
            let mut out = Vec::new();
            if let Some(thinking) = thinking.as_deref().filter(|value| !value.trim().is_empty()) {
                match view_mode {
                    LiveViewMode::Focused => out.push(SessionViewLine {
                        status: Status::Active,
                        text: retained_session_event_line(
                            Status::Active,
                            "thinking",
                            &truncate_single_line(thinking, 96),
                        ),
                        continuation: false,
                    }),
                    LiveViewMode::Compact | LiveViewMode::Full => {
                        let payload = render_payload(thinking, prefs);
                        let mut lines = payload.rendered.lines();
                        if let Some(first) = lines.next() {
                            out.push(SessionViewLine {
                                status: Status::Active,
                                text: retained_session_event_line_raw(Status::Active, "thinking", first),
                                continuation: false,
                            });
                            for line in lines {
                                out.push(SessionViewLine {
                                    status: Status::Active,
                                    text: line.to_string(),
                                    continuation: true,
                                });
                            }
                        }
                    }
                }
            }
            if !content.trim().is_empty() {
                match view_mode {
                    LiveViewMode::Focused => out.push(SessionViewLine {
                        status: Status::Active,
                        text: retained_session_event_line(
                            Status::Active,
                            "assistant",
                            &truncate_single_line(content, 96),
                        ),
                        continuation: false,
                    }),
                    LiveViewMode::Compact | LiveViewMode::Full => {
                        let highlighted = render_assistant_content(content.trim(), prefs).rendered;
                        let mut lines = highlighted.split('\n');
                        if let Some(first) = lines.next() {
                            out.push(SessionViewLine {
                                status: Status::Active,
                                text: retained_session_event_line_raw(
                                    Status::Active,
                                    "assistant",
                                    first,
                                ),
                                continuation: false,
                            });
                            for line in lines {
                                out.push(SessionViewLine {
                                    status: Status::Active,
                                    text: line.to_string(),
                                    continuation: true,
                                });
                            }
                        }
                    }
                }
            }
            out
        }
        TranscriptEvent::ToolCall { tool, input, .. } => match view_mode {
            LiveViewMode::Focused => vec![SessionViewLine {
                status: Status::Working,
                text: retained_session_event_line(
                    Status::Working,
                    &format!("tool {tool}"),
                    &transcript_tool_summary(tool, input),
                ),
                continuation: false,
            }],
            LiveViewMode::Compact => {
                let mut out = vec![SessionViewLine {
                    status: Status::Working,
                    text: retained_session_event_line(
                        Status::Working,
                        &format!("tool {tool}"),
                        &transcript_tool_summary(tool, input),
                    ),
                    continuation: false,
                }];
                if let Some(rendered) = render_tool_input(tool, input, prefs) {
                    for line in preview_rendered_lines(&rendered, 5) {
                        out.push(SessionViewLine {
                            status: Status::Working,
                            text: line,
                            continuation: true,
                        });
                    }
                }
                out
            }
            LiveViewMode::Full => {
                let mut out = vec![SessionViewLine {
                    status: Status::Working,
                    text: retained_session_event_line(
                        Status::Working,
                        &format!("tool {tool}"),
                        &transcript_tool_summary(tool, input),
                    ),
                    continuation: false,
                }];
                if let Some(rendered) = render_tool_input(tool, input, prefs) {
                    out.extend(rendered.lines().map(|line| SessionViewLine {
                        status: Status::Working,
                        text: line.to_string(),
                        continuation: true,
                    }));
                }
                out
            }
        },
        TranscriptEvent::ToolResult {
            output,
            error,
            duration_ms,
            ..
        } => {
            let status = if error.is_some() {
                Status::Failed
            } else {
                Status::Complete
            };
            let label = if error.is_some() {
                "tool error"
            } else {
                "tool result"
            };
            let raw = error.as_deref().unwrap_or(output.as_str());
            let payload = render_payload(raw, prefs);
            match view_mode {
                LiveViewMode::Focused => vec![SessionViewLine {
                    status,
                    text: retained_session_event_line(
                        status,
                        label,
                        &session_payload_summary(&payload, *duration_ms),
                    ),
                    continuation: false,
                }],
                LiveViewMode::Compact => {
                    let mut out = vec![SessionViewLine {
                        status,
                        text: retained_session_event_line(
                            status,
                            label,
                            &session_payload_summary(&payload, *duration_ms),
                        ),
                        continuation: false,
                    }];
                    if error.is_some() {
                        for line in render_payload_preview_lines(&payload, 3) {
                            out.push(SessionViewLine {
                                status,
                                text: line,
                                continuation: true,
                            });
                        }
                    }
                    out
                }
                LiveViewMode::Full => {
                    let mut out = vec![SessionViewLine {
                        status,
                        text: retained_session_event_line(
                            status,
                            label,
                            &session_payload_summary(&payload, *duration_ms),
                        ),
                        continuation: false,
                    }];
                    for line in session_rich_payload_lines(&payload) {
                        out.push(SessionViewLine {
                            status,
                            text: line,
                            continuation: true,
                        });
                    }
                    out
                }
            }
        }
        TranscriptEvent::FileEdit { path, kind, diff } => match view_mode {
            LiveViewMode::Focused => vec![SessionViewLine {
                status: Status::Complete,
                text: retained_session_event_line(
                    Status::Complete,
                    "file edit",
                    &format!("{} {}", format!("{kind:?}").to_lowercase(), path),
                ),
                continuation: false,
            }],
            LiveViewMode::Compact => {
                let payload = render_payload(diff, prefs);
                let mut out = vec![SessionViewLine {
                    status: Status::Complete,
                    text: retained_session_event_line(
                        Status::Complete,
                        "file edit",
                        &format!(
                            "{} {}  ·  {}",
                            format!("{kind:?}").to_lowercase(),
                            path,
                            payload.headline
                        ),
                    ),
                    continuation: false,
                }];
                for line in render_payload_preview_lines(&payload, 8) {
                    out.push(SessionViewLine {
                        status: Status::Complete,
                        text: line,
                        continuation: true,
                    });
                }
                out
            }
            LiveViewMode::Full => {
                let payload = render_payload(diff, prefs);
                let mut out = vec![SessionViewLine {
                    status: Status::Complete,
                    text: retained_session_event_line(
                        Status::Complete,
                        "file edit",
                        &format!(
                            "{} {}  ·  {}",
                            format!("{kind:?}").to_lowercase(),
                            path,
                            payload.headline
                        ),
                    ),
                    continuation: false,
                }];
                for line in session_rich_payload_lines(&payload) {
                    out.push(SessionViewLine {
                        status: Status::Complete,
                        text: line,
                        continuation: true,
                    });
                }
                out
            }
        },
        TranscriptEvent::CommandRun {
            argv,
            cwd,
            exit_code,
            ..
        } => vec![SessionViewLine {
            status: if *exit_code == 0 {
                Status::Complete
            } else {
                Status::Failed
            },
            text: retained_session_event_line(
                if *exit_code == 0 {
                    Status::Complete
                } else {
                    Status::Failed
                },
                "command",
                &format!(
                    "{}  ·  cwd {}  ·  exit {}",
                    truncate_single_line(&argv.join(" "), 64),
                    truncate_single_line(cwd, 24),
                    exit_code
                ),
            ),
            continuation: false,
        }],
        TranscriptEvent::ActionEmitted {
            kind,
            allowed,
            applied,
            reason,
            ..
        } => {
            let mut detail = format!("action  ·  {kind}  ·  allowed={allowed} applied={applied}");
            if let Some(reason) = reason.as_deref().filter(|value| !value.trim().is_empty()) {
                detail.push_str("  ·  ");
                detail.push_str(&truncate_single_line(reason, 64));
            }
            vec![SessionViewLine {
                status: if *applied {
                    Status::Complete
                } else if *allowed {
                    Status::Awaiting
                } else {
                    Status::Failed
                },
                text: retained_session_event_line_raw(
                    if *applied {
                        Status::Complete
                    } else if *allowed {
                        Status::Awaiting
                    } else {
                        Status::Failed
                    },
                    "action",
                    &detail,
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::ToolAudit {
            tool,
            declared,
            granted,
            blocked,
            decision,
            ..
        } => {
            // Every call is audited; only a denial or an ungranted `actions:`
            // entry adds anything to the call's own row.
            if !rupu_transcript::grant::tool_audit_notable(*blocked, *declared, *granted) {
                return Vec::new();
            }
            let detail = rupu_transcript::grant::tool_audit_detail(
                tool,
                *declared,
                *granted,
                *blocked,
                decision.as_deref(),
            );
            vec![SessionViewLine {
                status: if *blocked {
                    Status::Failed
                } else {
                    Status::Complete
                },
                text: retained_session_event_line_raw(
                    if *blocked {
                        Status::Failed
                    } else {
                        Status::Complete
                    },
                    "tool audit",
                    &detail,
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::GateRequested {
            gate_id,
            prompt,
            decision,
            decided_by,
        } => {
            let mut detail = format!(
                "approval gate  ·  {gate_id}  ·  {}",
                truncate_single_line(prompt, 72)
            );
            if let Some(decision) = decision.as_deref() {
                detail.push_str(&format!("  ·  decision {decision}"));
            }
            if let Some(decided_by) = decided_by.as_deref() {
                detail.push_str(&format!("  ·  by {decided_by}"));
            }
            vec![SessionViewLine {
                status: Status::Awaiting,
                text: retained_session_event_line_raw(Status::Awaiting, "approval gate", &detail),
                continuation: false,
            }]
        }
        TranscriptEvent::TurnEnd {
            turn_idx,
            tokens_in,
            tokens_out,
            ..
        } => {
            if view_mode == LiveViewMode::Compact {
                return Vec::new();
            }
            vec![SessionViewLine {
                status: Status::Complete,
                text: retained_session_event_line(
                    Status::Complete,
                    "turn complete",
                    &format!(
                        "turn {turn_idx}  ·  in {} out {}",
                        tokens_in.unwrap_or(0),
                        tokens_out.unwrap_or(0)
                    ),
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::Usage {
            provider,
            model,
            input_tokens,
            output_tokens,
            cached_tokens,
            ..
        } => {
            if view_mode == LiveViewMode::Compact {
                return Vec::new();
            }
            vec![SessionViewLine {
                status: Status::Active,
                text: retained_session_event_line_raw(
                    Status::Active,
                    "usage",
                    &format!(
                        "{provider} · {model}  ·  in {input_tokens} out {output_tokens} cached {cached_tokens}"
                    ),
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::RunComplete {
            status,
            total_tokens,
            duration_ms,
            error,
            ..
        } => {
            let mut detail = format!(
                "run complete  ·  status {}  ·  {}ms  ·  {} tokens",
                format!("{status:?}").to_lowercase(),
                duration_ms,
                total_tokens
            );
            if let Some(error) = error.as_deref().filter(|value| !value.trim().is_empty()) {
                detail.push_str("  ·  ");
                detail.push_str(&truncate_single_line(error, 72));
            }
            vec![SessionViewLine {
                status: match status {
                    RunStatus::Ok => Status::Complete,
                    RunStatus::Error | RunStatus::Aborted => Status::Failed,
                },
                text: retained_session_event_line_raw(
                    match status {
                        RunStatus::Ok => Status::Complete,
                        RunStatus::Error | RunStatus::Aborted => Status::Failed,
                    },
                    "run complete",
                    &detail,
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::Thinking { text, provider, .. } => {
            match text.as_deref().filter(|t| !t.trim().is_empty()) {
                None => vec![SessionViewLine {
                    status: Status::Active,
                    text: retained_session_event_line(
                        Status::Active,
                        "thinking",
                        &format!("[redacted reasoning · {provider}]"),
                    ),
                    continuation: false,
                }],
                Some(t) => match view_mode {
                    LiveViewMode::Focused => vec![SessionViewLine {
                        status: Status::Active,
                        text: retained_session_event_line(Status::Active, "thinking", &truncate_single_line(t, 96)),
                        continuation: false,
                    }],
                    LiveViewMode::Compact | LiveViewMode::Full => {
                        let payload = render_payload(t, prefs);
                        let mut lines = payload.rendered.lines();
                        let mut out = Vec::new();
                        if let Some(first) = lines.next() {
                            out.push(SessionViewLine {
                                status: Status::Active,
                                text: retained_session_event_line_raw(Status::Active, "thinking", first),
                                continuation: false,
                            });
                            for line in lines {
                                out.push(SessionViewLine {
                                    status: Status::Active,
                                    text: line.to_string(),
                                    continuation: true,
                                });
                            }
                        }
                        out
                    }
                },
            }
        }
        TranscriptEvent::ThinkingDelta { .. } => Vec::new(),
        TranscriptEvent::UserMessage { content } => vec![SessionViewLine {
            status: Status::Active,
            text: retained_session_event_line(Status::Active, "prompt", &truncate_single_line(content, 96)),
            continuation: false,
        }],
        TranscriptEvent::Seed {
            message_count,
            source_transcript,
            ..
        } => {
            let detail = match source_transcript {
                Some(src) => format!(
                    "{message_count} prior messages seed this run  ·  from {}",
                    truncate_single_line(src, 48)
                ),
                None => format!("{message_count} prior messages seed this run"),
            };
            vec![SessionViewLine {
                status: Status::Active,
                text: retained_session_event_line_raw(Status::Active, "seed", &detail),
                continuation: false,
            }]
        }
        TranscriptEvent::Notice { kind, message } => vec![SessionViewLine {
            status: Status::Awaiting,
            text: retained_session_event_line_raw(
                Status::Awaiting,
                "notice",
                &format!("{kind}  ·  {}", truncate_single_line(message, 96)),
            ),
            continuation: false,
        }],
        TranscriptEvent::ToolGrant {
            entries,
            narrowed,
            unavailable,
            ..
        } => vec![SessionViewLine {
            status: Status::Active,
            text: retained_session_event_line_raw(
                Status::Active,
                "tools",
                &rupu_transcript::grant::tool_grant_line(entries, narrowed, unavailable),
            ),
            continuation: false,
        }],
        TranscriptEvent::SkillIndex { skills } => vec![SessionViewLine {
            status: Status::Active,
            text: retained_session_event_line_raw(
                Status::Active,
                "skills",
                &rupu_transcript::skills::skill_index_line(skills),
            ),
            continuation: false,
        }],
        TranscriptEvent::Message {
            direction,
            kind,
            from,
            to,
            body,
            ..
        } => vec![SessionViewLine {
            status: Status::Active,
            text: retained_session_event_line_raw(Status::Active, "message", &rupu_transcript::messages::message_line(*direction, kind, from, to.as_deref(), body)),
            continuation: false,
        }],
        TranscriptEvent::Injected {
            source,
            cadence,
            content,
            ..
        } => vec![SessionViewLine {
            status: Status::Active,
            text: retained_session_event_line_raw(Status::Active, "injected", &rupu_transcript::messages::injected_line(source, cadence, content)),
            continuation: false,
        }],
        TranscriptEvent::SkillLoad {
            name,
            content_hash,
            via,
            ..
        } => vec![SessionViewLine {
            status: Status::Active,
            text: retained_session_event_line_raw(
                Status::Active,
                "skills",
                &rupu_transcript::skills::skill_load_line(name, via, content_hash),
            ),
            continuation: false,
        }],
        TranscriptEvent::Compaction {
            seq,
            summarized_messages,
            backup_path,
            ..
        } => vec![SessionViewLine {
            status: Status::Active,
            text: retained_session_event_line_raw(
                Status::Active,
                "compaction",
                &format!(
                    "seq {seq}  ·  summarized {summarized_messages} messages  ·  backup {backup_path}"
                ),
            ),
            continuation: false,
        }],
        TranscriptEvent::NetFlow { flow } => {
            let ok = flow.status.is_some_and(|s| s < 400) && flow.error.is_none();
            let status = if ok { Status::Complete } else { Status::Failed };
            vec![SessionViewLine {
                status,
                text: retained_session_event_line_raw(
                    status,
                    "net flow",
                    &format!(
                        "{} {}{}  ·  {}  ·  {}ms",
                        flow.method,
                        flow.host,
                        flow.path,
                        flow.status.map(|s| s.to_string()).unwrap_or_else(|| "-".into()),
                        flow.duration_ms.unwrap_or(0),
                    ),
                ),
                continuation: false,
            }]
        }
        TranscriptEvent::Outcome { .. }
        | TranscriptEvent::Recovery { .. }
        | TranscriptEvent::AssistantBlock { .. }
        | TranscriptEvent::ToolApproval { .. } | TranscriptEvent::Unknown { .. } => crate::output::outcome_row::outcome_event_row(event)
            .into_iter()
            .map(|(status, label, text)| SessionViewLine {
                status,
                text: retained_session_event_line_raw(status, label, &text),
                continuation: false,
            })
            .collect(),
    }
}

fn session_payload_summary(payload: &RenderedPayload, duration_ms: u64) -> String {
    let detail = truncate_single_line(&payload.headline, 84);
    if duration_ms > 0 {
        format!("{detail}  ·  {duration_ms}ms")
    } else {
        detail
    }
}

fn session_rich_payload_lines(payload: &RenderedPayload) -> Vec<String> {
    payload
        .rendered
        .lines()
        .map(|line| line.to_string())
        .collect()
}

fn retained_session_kv_row(
    label: &str,
    value: &str,
    width: usize,
    status: crate::output::palette::Status,
) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, &format!("{label:<10}"), status.color());
    let _ = palette::write_colored(
        &mut buf,
        &truncate_single_line(value, width.saturating_sub(11)),
        DIM,
    );
    truncate_ansi_line(&buf, width)
}

fn retained_session_event_line(
    status: crate::output::palette::Status,
    label: &str,
    detail: &str,
) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, status.color());
    let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
    let _ = palette::write_colored(&mut buf, detail, DIM);
    buf
}

fn retained_session_event_line_raw(
    status: crate::output::palette::Status,
    label: &str,
    detail: &str,
) -> String {
    let mut buf = String::new();
    let _ = palette::write_bold_colored(&mut buf, label, status.color());
    if !detail.is_empty() {
        let _ = palette::write_colored(&mut buf, "  ·  ", DIM);
        buf.push_str(detail);
    }
    buf
}

fn truncate_ansi_line(value: &str, width: usize) -> String {
    if visible_len(value) <= width {
        value.to_string()
    } else {
        wrap_with_ansi(value, width)
            .into_iter()
            .next()
            .unwrap_or_default()
    }
}

fn transcript_tool_summary(tool: &str, input: &serde_json::Value) -> String {
    crate::output::workflow_printer::tool_summary(tool, input)
}

fn append_session_help_lines(state: &mut SessionInteractiveState) {
    state.push_line(
        crate::output::palette::Status::Active,
        "help  ·  type or /command  ·  Tab complete /  ·  Enter send or queue  ·  Ctrl-U clear  ·  Ctrl-W word  ·  Esc cancel turn  ·  Ctrl-F cycle view  ·  ↑/↓ scroll  ·  Ctrl-D detach  ·  Ctrl-C quit  ·  F1 help",
    );
    state.push_line(
        crate::output::palette::Status::Active,
        "commands  ·  /help /status /history /runs /transcript /cancel /stop /detach /quit /workflow ... /session ... /issues ...  ·  prompts queue while a turn is running",
    );
}

fn append_session_status_lines(state: &mut SessionInteractiveState, session: &SessionRecord) {
    state.push_line(
        session_attach_status(session.status),
        format!("status  ·  {}", session_status_detail(session)),
    );
    if let Some(detail) = session_route_detail(session) {
        state.push_line(
            crate::output::palette::Status::Active,
            format!("route  ·  {detail}"),
        );
    }
    state.push_line(
        crate::output::palette::Status::Active,
        format!("workspace  ·  {}", session_workspace_detail(session)),
    );
    state.push_line(
        crate::output::palette::Status::Active,
        format!("usage  ·  {}", session_usage_detail(session)),
    );
    if let Some(prompt) = session_recent_prompt(session) {
        state.push_line(
            crate::output::palette::Status::Active,
            format!("last prompt  ·  {prompt}"),
        );
    }
    if let Some(error) = session
        .last_error
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        state.push_line(
            crate::output::palette::Status::Failed,
            format!("last error  ·  {}", truncate_single_line(error, 96)),
        );
    }
}

fn append_session_history_lines(state: &mut SessionInteractiveState, session: &SessionRecord) {
    if session.runs.is_empty() {
        state.push_line(
            crate::output::palette::Status::Skipped,
            "history  ·  no prior turns",
        );
        return;
    }
    for run in session.runs.iter().rev().take(5) {
        state.push_line(
            crate::output::palette::Status::Active,
            format!(
                "history  ·  {}  ·  {}",
                crate::output::ids::compact_id(&run.run_id),
                truncate_single_line(&run.prompt, 72)
            ),
        );
    }
}

fn append_session_transcript_lines(state: &mut SessionInteractiveState, session: &SessionRecord) {
    let detail = session
        .active_transcript_path
        .as_ref()
        .or(session.last_transcript_path.as_ref())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "no transcript".into());
    state.push_line(
        crate::output::palette::Status::Active,
        format!("transcript  ·  {detail}"),
    );
}

fn append_session_runs_lines(state: &mut SessionInteractiveState, session: &SessionRecord) {
    if session.runs.is_empty() {
        state.push_line(crate::output::palette::Status::Skipped, "runs  ·  no runs");
        return;
    }
    for run in session.runs.iter().rev().take(5) {
        let status = run
            .status
            .map(|value| format!("{:?}", value).to_lowercase())
            .unwrap_or_else(|| "running".into());
        state.push_line(
            crate::output::palette::Status::Active,
            format!(
                "run  ·  {status}  ·  {}",
                crate::output::ids::compact_id(&run.run_id)
            ),
        );
    }
}

/// How often the live header re-runs the audit for its `coverage N/M`
/// indicator. The counts only move when a turn writes new assertions, so a
/// few seconds of staleness is invisible while keeping IO off the redraw path.
const COVERAGE_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Compute `(complete_concerns, total_concerns)` for the session's coverage
/// ledger. Returns `None` when the agent declares no `concerns:`, the ledger
/// hasn't been created yet (no turn has run), the audit errors, or the
/// effective catalog is empty — in every one of those cases the header simply
/// omits the indicator rather than showing a misleading `0/0`.
fn session_coverage_summary(session: &SessionRecord) -> Option<(usize, usize)> {
    session.concerns.as_ref()?;
    let target = rupu_coverage::target_id(&session.workspace_path, &session.session_id);
    let paths = rupu_coverage::CoveragePaths::new(&session.workspace_path, &target);
    if !paths.catalog.exists() {
        return None;
    }
    let report = rupu_coverage::run_audit(&paths).ok()?;
    if report.total_concerns == 0 {
        return None;
    }
    Some((report.complete_concerns, report.total_concerns))
}

fn append_session_coverage_lines(state: &mut SessionInteractiveState, session: &SessionRecord) {
    if session.concerns.is_none() {
        state.push_line(
            crate::output::palette::Status::Skipped,
            "coverage  ·  this session's agent doesn't declare `concerns:`",
        );
        return;
    }
    let target = rupu_coverage::target_id(&session.workspace_path, &session.session_id);
    let paths = rupu_coverage::CoveragePaths::new(&session.workspace_path, &target);
    if !paths.catalog.exists() {
        state.push_line(
            crate::output::palette::Status::Skipped,
            "coverage  ·  no ledger yet for this session (run a turn first)",
        );
        return;
    }
    let report = match rupu_coverage::run_audit(&paths) {
        Ok(r) => r,
        Err(e) => {
            state.push_line(
                crate::output::palette::Status::Failed,
                format!("coverage  ·  audit error: {e}"),
            );
            return;
        }
    };
    state.push_line(
        crate::output::palette::Status::Active,
        format!(
            "coverage  ·  {}/{} concerns complete  ·  {} gap files",
            report.complete_concerns, report.total_concerns, report.total_gap_files
        ),
    );
    // Show the worst-offending concerns (top 5 by gap-file count).
    let mut sorted: Vec<&rupu_coverage::ConcernCoverage> = report.concerns.iter().collect();
    sorted.sort_by_key(|b| std::cmp::Reverse(b.gap_files.len()));
    for c in sorted.iter().take(5).filter(|c| !c.is_complete()) {
        state.push_line(
            crate::output::palette::Status::Awaiting,
            format!(
                "  GAP  ·  {}  ·  {} of {} files unasserted",
                c.concern_id,
                c.gap_files.len(),
                c.in_scope_files.len()
            ),
        );
    }
    let disagreements = report.cross_model.iter().filter(|x| x.disagreement).count();
    if disagreements > 0 {
        state.push_line(
            crate::output::palette::Status::Awaiting,
            format!(
                "cross-model  ·  {disagreements} (concern, file) pair(s) with model disagreement",
            ),
        );
    }
    if !report.serendipitous.is_empty() {
        state.push_line(
            crate::output::palette::Status::Active,
            format!(
                "serendipitous findings  ·  {} cluster(s)",
                report.serendipitous.len()
            ),
        );
    }
}

fn handle_attach_keypress(
    global: &Path,
    session: &SessionRecord,
    printer: &mut crate::output::LineStreamPrinter,
) -> anyhow::Result<AttachControl> {
    if !event::poll(std::time::Duration::from_millis(10))? {
        return Ok(AttachControl::Continue);
    }
    let CrosstermEvent::Key(key) = event::read()? else {
        return Ok(AttachControl::Continue);
    };
    if key.kind != KeyEventKind::Press {
        return Ok(AttachControl::Continue);
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char('d'), KeyModifiers::CONTROL)
        | (KeyCode::Char(']'), KeyModifiers::CONTROL) => {
            Ok(AttachControl::Exit(AttachExit::Detach))
        }
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => Ok(AttachControl::Exit(AttachExit::Quit)),
        (KeyCode::Esc, _) => {
            if session.status == SessionStatus::Running {
                cancel_active_turn(global, &session.session_id, printer)?;
                printer.sideband_event(
                    crate::output::palette::Status::Awaiting,
                    "cancel requested",
                    Some("press Enter once the session is idle to send the next prompt"),
                );
                return Ok(AttachControl::Continue);
            }
            Ok(AttachControl::Continue)
        }
        (KeyCode::F(1), _) => {
            render_attach_help(printer);
            Ok(AttachControl::Continue)
        }
        (KeyCode::Enter, _) => {
            if session.status == SessionStatus::Running {
                printer.sideband_event(
                    crate::output::palette::Status::Awaiting,
                    "session busy",
                    Some(
                        session
                            .active_run_id
                            .as_deref()
                            .map(crate::output::ids::compact_id)
                            .as_deref()
                            .unwrap_or("turn still running"),
                    ),
                );
                return Ok(AttachControl::Continue);
            }
            if session.status == SessionStatus::Stopped {
                printer.sideband_event(
                    crate::output::palette::Status::Failed,
                    "session stopped",
                    Some("use `rupu session start` to create a new one"),
                );
                return Ok(AttachControl::Continue);
            }
            match prompt_for_session_input(printer, &session.session_id)? {
                SessionInput::Submit(input) => {
                    return handle_session_input(global, session, printer, input);
                }
                SessionInput::Cancelled => {
                    printer.sideband_event(
                        crate::output::palette::Status::Skipped,
                        "prompt cancelled",
                        None,
                    );
                }
                SessionInput::Empty => {}
            }
            Ok(AttachControl::Continue)
        }
        _ => Ok(AttachControl::Continue),
    }
}

fn prompt_for_session_input(
    printer: &crate::output::LineStreamPrinter,
    session_id: &str,
) -> anyhow::Result<SessionInput> {
    let multi = printer.multi_handle();
    multi.suspend(|| -> anyhow::Result<SessionInput> {
        let mut stderr = io::stderr();
        let mut line = String::new();
        draw_session_prompt(&mut stderr, session_id, &line)?;
        loop {
            let CrosstermEvent::Key(KeyEvent {
                code,
                modifiers,
                kind,
                ..
            }) = event::read()?
            else {
                continue;
            };
            if kind != KeyEventKind::Press {
                continue;
            }
            match (code, modifiers) {
                (KeyCode::Esc, _) => {
                    clear_session_prompt(&mut stderr)?;
                    writeln!(stderr)?;
                    return Ok(SessionInput::Cancelled);
                }
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    clear_session_prompt(&mut stderr)?;
                    writeln!(stderr)?;
                    return Ok(SessionInput::Cancelled);
                }
                (KeyCode::Enter, _) => {
                    clear_session_prompt(&mut stderr)?;
                    writeln!(stderr)?;
                    let value = line.trim().to_string();
                    if value.is_empty() {
                        return Ok(SessionInput::Empty);
                    }
                    return Ok(SessionInput::Submit(value));
                }
                (KeyCode::Backspace, _) => {
                    line.pop();
                }
                (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                    line.push(ch);
                }
                _ => {}
            }
            draw_session_prompt(&mut stderr, session_id, &line)?;
        }
    })
}

fn draw_session_prompt(
    stderr: &mut io::Stderr,
    session_id: &str,
    line: &str,
) -> anyhow::Result<()> {
    write!(stderr, "\r\x1b[2Ksession {session_id}> {line}")?;
    stderr.flush()?;
    Ok(())
}

fn clear_session_prompt(stderr: &mut io::Stderr) -> anyhow::Result<()> {
    write!(stderr, "\r\x1b[2K")?;
    stderr.flush()?;
    Ok(())
}

fn handle_session_input(
    global: &Path,
    session: &SessionRecord,
    printer: &mut crate::output::LineStreamPrinter,
    input: String,
) -> anyhow::Result<AttachControl> {
    if let Some(command) = parse_attach_command(&input) {
        return execute_attach_command(global, session, printer, command);
    }
    if input.starts_with('/') && !input.starts_with("//") {
        printer.sideband_event(
            crate::output::palette::Status::Failed,
            "unknown command",
            Some(input.trim()),
        );
        return Ok(AttachControl::Continue);
    }
    let prompt = if let Some(escaped) = input.strip_prefix("//") {
        format!("/{escaped}")
    } else {
        input.clone()
    };
    let run_id = launch_turn_detached(global, &session.session_id, prompt.clone())?;
    let detail = format!(
        "{}  ·  {}",
        crate::output::ids::compact_id(&run_id),
        truncate_single_line(prompt.as_str(), 72)
    );
    printer.sideband_event(
        crate::output::palette::Status::Working,
        "queued prompt",
        Some(&detail),
    );
    Ok(AttachControl::Continue)
}

const SLASH_COMPLETION_VISIBLE_ROWS: usize = 8;

fn slash_completion_candidates(query: &str) -> Vec<usize> {
    let needle = query.to_lowercase();
    SLASH_COMMANDS
        .iter()
        .enumerate()
        .filter(|(_, cmd)| cmd.name.starts_with(&needle))
        .map(|(idx, _)| idx)
        .collect()
}

fn slash_completion_query(buffer: &str) -> Option<String> {
    let trimmed = buffer.strip_prefix('/')?;
    // Argument completion is out of scope; once the user types a space we
    // assume they've moved past the root and the popup closes.
    if trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    Some(trimmed.to_string())
}

fn slash_completion_open(state: &mut SessionInteractiveState) {
    let Some(query) = slash_completion_query(&state.input_buffer) else {
        return;
    };
    let candidates = slash_completion_candidates(&query);
    if candidates.is_empty() {
        return;
    }
    state.completion = Some(CompletionState {
        query,
        candidates,
        index: 0,
        scroll_offset: 0,
    });
}

fn slash_completion_refilter(state: &mut SessionInteractiveState) {
    if state.completion.is_none() {
        return;
    }
    let Some(query) = slash_completion_query(&state.input_buffer) else {
        state.completion = None;
        return;
    };
    let candidates = slash_completion_candidates(&query);
    if candidates.is_empty() {
        state.completion = None;
        return;
    }
    if let Some(c) = state.completion.as_mut() {
        c.query = query;
        c.candidates = candidates;
        c.index = 0;
        c.scroll_offset = 0;
    }
}

fn slash_completion_advance(state: &mut SessionInteractiveState) {
    let Some(c) = state.completion.as_mut() else {
        return;
    };
    if c.candidates.is_empty() {
        return;
    }
    c.index = (c.index + 1) % c.candidates.len();
    adjust_scroll_offset(c);
}

fn slash_completion_retreat(state: &mut SessionInteractiveState) {
    let Some(c) = state.completion.as_mut() else {
        return;
    };
    if c.candidates.is_empty() {
        return;
    }
    c.index = if c.index == 0 {
        c.candidates.len() - 1
    } else {
        c.index - 1
    };
    adjust_scroll_offset(c);
}

fn adjust_scroll_offset(c: &mut CompletionState) {
    let window = SLASH_COMPLETION_VISIBLE_ROWS;
    if c.index < c.scroll_offset {
        c.scroll_offset = c.index;
    } else if c.index >= c.scroll_offset + window {
        c.scroll_offset = c.index + 1 - window;
    }
}

fn slash_completion_accept(state: &mut SessionInteractiveState) {
    let Some(c) = state.completion.as_ref() else {
        return;
    };
    let Some(&cmd_idx) = c.candidates.get(c.index) else {
        return;
    };
    let cmd = &SLASH_COMMANDS[cmd_idx];
    state.input_buffer.clear();
    state.input_buffer.push('/');
    state.input_buffer.push_str(cmd.name);
    if cmd.routed {
        state.input_buffer.push(' ');
    }
    state.completion = None;
}

fn execute_attach_command(
    global: &Path,
    session: &SessionRecord,
    printer: &mut crate::output::LineStreamPrinter,
    command: AttachCommand,
) -> anyhow::Result<AttachControl> {
    match command {
        AttachCommand::Help => render_attach_help(printer),
        AttachCommand::Status => render_session_status(printer, session),
        AttachCommand::History => render_session_history(printer, session),
        AttachCommand::Transcript => render_session_transcript(printer, session),
        AttachCommand::Runs => render_session_runs(printer, session),
        AttachCommand::Cancel => cancel_active_turn(global, &session.session_id, printer)?,
        AttachCommand::Compact => {
            if session.effective_context_window().is_none() {
                printer.sideband_event(
                    crate::output::palette::Status::Failed,
                    "compact unavailable",
                    Some("this session's model limits are unknown and it has no contextWindowTokens; use `rupu session compact <id> --window <n>`"),
                );
            } else {
                match enqueue_compact_request(global, &session.session_id) {
                    Ok(run_id) => printer.sideband_event(
                        crate::output::palette::Status::Working,
                        "compacting context",
                        Some(&run_id),
                    ),
                    Err(e) => printer.sideband_event(
                        crate::output::palette::Status::Failed,
                        "compact failed",
                        Some(&e.to_string()),
                    ),
                }
            }
        }
        AttachCommand::Stop => {
            stop_session_in_place(global, &session.session_id)?;
            printer.sideband_event(
                crate::output::palette::Status::Failed,
                "session stopped",
                Some(&session.session_id),
            );
        }
        AttachCommand::Detach => return Ok(AttachControl::Exit(AttachExit::Detach)),
        AttachCommand::Quit => return Ok(AttachControl::Exit(AttachExit::Quit)),
        AttachCommand::Coverage => render_session_coverage(printer, session),
        AttachCommand::Routed(_) => {
            printer.sideband_event(
                crate::output::palette::Status::Awaiting,
                "namespace commands",
                Some("inline /workflow /session /transcript /issues are available in retained session attach only"),
            );
        }
    }
    Ok(AttachControl::Continue)
}

fn render_attach_help_hint(printer: &mut crate::output::LineStreamPrinter) {
    printer.sideband_event(
        crate::output::palette::Status::Active,
        "controls",
        Some("Enter prompt  ·  Esc cancel turn  ·  Ctrl-D detach  ·  Ctrl-C quit  ·  F1 help"),
    );
}

fn render_attach_help(printer: &mut crate::output::LineStreamPrinter) {
    printer.sideband_event(
        crate::output::palette::Status::Active,
        "keys",
        Some("Enter prompt  ·  Ctrl-U clear  ·  Ctrl-W delete word  ·  Esc cancel turn  ·  Ctrl-D detach  ·  Ctrl-C quit  ·  F1 help"),
    );
    printer.sideband_event(
        crate::output::palette::Status::Active,
        "commands",
        Some("/help /status /history /runs /transcript /cancel /stop /workflow ... /session ... /issues ..."),
    );
}

fn render_session_status(printer: &mut crate::output::LineStreamPrinter, session: &SessionRecord) {
    printer.sideband_event(
        session_attach_status(session.status),
        "status",
        Some(&session_status_detail(session)),
    );
    if let Some(detail) = session_route_detail(session) {
        printer.sideband_event(
            crate::output::palette::Status::Active,
            "route",
            Some(&detail),
        );
    }
    printer.sideband_event(
        crate::output::palette::Status::Active,
        "workspace",
        Some(&session_workspace_detail(session)),
    );
    printer.sideband_event(
        crate::output::palette::Status::Active,
        "usage",
        Some(&session_usage_detail(session)),
    );
    if let Some(prompt) = session_recent_prompt(session) {
        printer.sideband_event(
            crate::output::palette::Status::Active,
            "last prompt",
            Some(&prompt),
        );
    }
    if let Some(error) = session
        .last_error
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        printer.sideband_event(
            crate::output::palette::Status::Failed,
            "last error",
            Some(&truncate_single_line(error, 96)),
        );
    }
}

fn render_session_history(printer: &mut crate::output::LineStreamPrinter, session: &SessionRecord) {
    if session.runs.is_empty() {
        printer.sideband_event(
            crate::output::palette::Status::Skipped,
            "history",
            Some("no prior turns"),
        );
        return;
    }
    for run in session.runs.iter().rev().take(5) {
        let detail = format!(
            "{}  ·  {}",
            run.run_id,
            truncate_single_line(&run.prompt, 72)
        );
        printer.sideband_event(
            crate::output::palette::Status::Active,
            "history",
            Some(&detail),
        );
    }
}

fn render_session_transcript(
    printer: &mut crate::output::LineStreamPrinter,
    session: &SessionRecord,
) {
    let detail = session
        .active_transcript_path
        .as_ref()
        .or(session.last_transcript_path.as_ref())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "no transcript".into());
    printer.sideband_event(
        crate::output::palette::Status::Active,
        "transcript",
        Some(&detail),
    );
}

fn render_session_runs(printer: &mut crate::output::LineStreamPrinter, session: &SessionRecord) {
    if session.runs.is_empty() {
        printer.sideband_event(
            crate::output::palette::Status::Skipped,
            "runs",
            Some("no runs"),
        );
        return;
    }
    for run in session.runs.iter().rev().take(5) {
        let status = run
            .status
            .map(|value| format!("{:?}", value).to_lowercase())
            .unwrap_or_else(|| "running".into());
        let detail = format!("{status}  ·  {}", run.run_id);
        printer.sideband_event(crate::output::palette::Status::Active, "run", Some(&detail));
    }
}

fn render_session_coverage(
    printer: &mut crate::output::LineStreamPrinter,
    session: &SessionRecord,
) {
    if session.concerns.is_none() {
        printer.sideband_event(
            crate::output::palette::Status::Skipped,
            "coverage",
            Some("this session's agent doesn't declare `concerns:`"),
        );
        return;
    }
    let target = rupu_coverage::target_id(&session.workspace_path, &session.session_id);
    let paths = rupu_coverage::CoveragePaths::new(&session.workspace_path, &target);
    if !paths.catalog.exists() {
        printer.sideband_event(
            crate::output::palette::Status::Skipped,
            "coverage",
            Some("no ledger yet for this session (run a turn first)"),
        );
        return;
    }
    let report = match rupu_coverage::run_audit(&paths) {
        Ok(r) => r,
        Err(e) => {
            printer.sideband_event(
                crate::output::palette::Status::Failed,
                "coverage",
                Some(&format!("audit error: {e}")),
            );
            return;
        }
    };
    let summary = format!(
        "{}/{} concerns complete  ·  {} gap files",
        report.complete_concerns, report.total_concerns, report.total_gap_files
    );
    printer.sideband_event(
        crate::output::palette::Status::Active,
        "coverage",
        Some(&summary),
    );
}

fn render_session_attach_intro(
    printer: &mut crate::output::LineStreamPrinter,
    session: &SessionRecord,
) {
    let codename = crate::output::codename::display_codename(
        session.codename.as_deref(),
        &session.session_id,
        Some(&session.agent_name),
    );
    printer.session_header(&session.session_id, &session.agent_name, Some(&codename));
    printer.sideband_event(
        session_attach_status(session.status),
        "session",
        Some(&session_status_detail(session)),
    );
    if let Some(detail) = session_route_detail(session) {
        printer.sideband_event(
            crate::output::palette::Status::Active,
            "route",
            Some(&detail),
        );
    }
    render_attach_help_hint(printer);
}

fn session_attach_status(status: SessionStatus) -> crate::output::palette::Status {
    match status {
        SessionStatus::Idle => crate::output::palette::Status::Waiting,
        SessionStatus::Running => crate::output::palette::Status::Working,
        SessionStatus::Failed | SessionStatus::Stopped => crate::output::palette::Status::Failed,
    }
}

fn session_status_detail(session: &SessionRecord) -> String {
    let mut parts = vec![
        session.agent_name.clone(),
        session.status.as_str().to_string(),
        format!("turns {}", session.total_turns),
        format!("mode {}", session.permission_mode),
    ];
    if let Some(run_id) = session
        .active_run_id
        .as_deref()
        .or(session.last_run_id.as_deref())
    {
        parts.push(format!("run {}", crate::output::ids::compact_id(run_id)));
    }
    parts.join("  ·  ")
}

fn session_route_detail(session: &SessionRecord) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(repo_ref) = session.repo_ref.as_deref() {
        parts.push(format!("repo {}", truncate_single_line(repo_ref, 40)));
    }
    if let Some(target) = session.target.as_deref() {
        parts.push(format!("target {}", truncate_single_line(target, 52)));
    }
    if let Some(issue_ref) = session.issue_ref.as_deref() {
        parts.push(format!("issue {}", truncate_single_line(issue_ref, 52)));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("  ·  "))
    }
}

fn session_workspace_detail(session: &SessionRecord) -> String {
    let mut parts = vec![truncate_single_line(
        &session.workspace_path.display().to_string(),
        52,
    )];
    if let Some(strategy) = session.workspace_strategy.as_deref() {
        parts.push(strategy.to_string());
    }
    parts.join("  ·  ")
}

fn session_usage_detail(session: &SessionRecord) -> String {
    format!(
        "{}  ·  {}  ·  in {} out {}",
        truncate_single_line(&session.provider_name, 14),
        truncate_single_line(&session.model, 24),
        session.total_tokens_in,
        session.total_tokens_out
    )
}

/// Workspace-scoped label for the session header. Prefers the user-meaningful
/// repo reference (e.g. `Section9Labs/rupu`) when the session is bound to one,
/// falling back to the workspace directory's basename for local sessions.
fn session_header_label(session: &SessionRecord) -> String {
    if let Some(ref_str) = session.repo_ref.as_deref() {
        let stripped = ref_str
            .strip_prefix("github:")
            .or_else(|| ref_str.strip_prefix("gitlab:"))
            .unwrap_or(ref_str);
        return stripped.to_string();
    }
    session
        .workspace_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| session.workspace_id.clone())
}

fn session_session_totals_detail(session: &SessionRecord) -> String {
    let mut detail = String::new();
    let _ = palette::write_colored(&mut detail, session_upload_indicator(), BRAND);
    detail.push_str(&format!(
        "{} ",
        format_token_compact(session.total_tokens_in)
    ));
    let _ = palette::write_colored(&mut detail, session_download_indicator(), BRAND);
    detail.push_str(&format!(
        "{} ",
        format_token_compact(session.total_tokens_out)
    ));
    let _ = palette::write_colored(&mut detail, session_cache_indicator(), BRAND);
    detail.push_str(&format_token_compact(session.total_tokens_cached));
    detail
}

fn session_effort_detail(session: &SessionRecord) -> Option<String> {
    session
        .effort
        .map(|effort| format!("⚡{}", format!("{effort:?}").to_ascii_lowercase()))
}

/// Drop the `claude-` vendor prefix for a tighter status line. Other vendors
/// (e.g. OpenAI ids like `gpt-4o`) have no such prefix and are left as-is.
fn compact_model_name(model: &str) -> &str {
    model.strip_prefix("claude-").unwrap_or(model)
}

fn session_total_cost_detail(
    session: &SessionRecord,
    state: &SessionInteractiveState,
) -> Option<String> {
    let cost = session_total_cost(session, &state.pricing)?;
    // `*` marks an estimate that could not be priced exactly (a turn whose
    // calls may have crossed a long-context boundary but whose per-call
    // sizes are gone, an unreported cache-write count, …).
    Some(format!(
        "${:.2}{}",
        cost.usd,
        if cost.partial { "*" } else { "" }
    ))
}

/// A session's list-price estimate, priced the way the control plane prices
/// it: each turn's transcript (the live one included) is folded through the
/// shared usage index, so every call is priced at the long-context tier its
/// own input put it in, with cache reads and writes at their rates. A turn
/// whose transcript is gone contributes the totals recorded for it, and
/// whatever of the session's own totals no turn accounts for (an older
/// record, a turn not yet on record) is priced as one more row — those carry
/// no per-call sizes, so on a model with a long-context tier the figure is
/// partial when they could have crossed it. Totals carry no per-call time
/// either: a turn's are priced as of its start, the session's remainder as
/// of its last update. `None` when nothing has a price.
fn session_total_cost(
    session: &SessionRecord,
    pricing: &rupu_config::PricingConfig,
) -> Option<rupu_config::PricedCost> {
    let totals_row = |input, output, cached, at| {
        let row = rupu_transcript::UsageRow {
            provider: session.provider_name.clone(),
            model: session.model.clone(),
            agent: session.agent_name.clone(),
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            runs: 1,
            ..rupu_transcript::UsageRow::default()
        };
        rupu_orchestrator::usage_summary::dated_totals(row, at)
    };
    let mut labeled: Vec<(String, PathBuf)> = Vec::new();
    let mut rows: Vec<rupu_transcript::UsageRow> = Vec::new();
    for r in &session.runs {
        if r.transcript_path.is_file() {
            labeled.push((r.run_id.clone(), r.transcript_path.clone()));
        } else if r.total_tokens_in + r.total_tokens_out > 0 {
            rows.push(totals_row(
                r.total_tokens_in,
                r.total_tokens_out,
                r.total_tokens_cached,
                r.started_at,
            ));
        }
    }
    if let (Some(active), Some(id)) = (&session.active_transcript_path, &session.active_run_id) {
        if active.is_file() && !labeled.iter().any(|(_, p)| p == active) {
            labeled.push((id.clone(), active.clone()));
        }
    }
    if !labeled.is_empty() {
        rows.extend(
            rupu_orchestrator::usage_summary::transcripts_usage(&labeled)
                .rows
                .iter()
                .cloned(),
        );
    }
    // The session's counters are the authority on how much it used; price
    // what the turns don't account for at the session's model.
    let (covered_in, covered_out, covered_cached) =
        rows.iter().fold((0u64, 0u64, 0u64), |(i, o, c), r| {
            (i + r.input_tokens, o + r.output_tokens, c + r.cached_tokens)
        });
    let rest = (
        session.total_tokens_in.saturating_sub(covered_in),
        session.total_tokens_out.saturating_sub(covered_out),
        session.total_tokens_cached.saturating_sub(covered_cached),
    );
    if rest.0 + rest.1 > 0 {
        rows.push(totals_row(
            rest.0,
            rest.1,
            rest.2.min(rest.0),
            session.updated_at,
        ));
    }
    let mut total: Option<rupu_config::PricedCost> = None;
    for row in &rows {
        if let Some(c) = rupu_orchestrator::usage_summary::price_row(pricing, row) {
            let t = total.get_or_insert_with(Default::default);
            t.usd += c.usd;
            t.partial |= c.partial;
        }
    }
    total
}

fn format_token_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

// Compact token formatting (`1.2K` / `1.0M`) lives in
// `crate::output::fmt` so the status header and the live workflow run
// view share one implementation.
use crate::output::fmt::format_token_compact;

/// Build the context gauge segment for the status header, e.g. `ctx 52K/200K 26%`.
/// Measured against the session's effective input limit
/// (`SessionRecord::effective_context_window`: the resolved, possibly learned,
/// limit, else the agent pin). Returns `None` when no input limit is known or
/// `last_input` is 0.
fn session_context_gauge(
    session: &SessionRecord,
    state: &SessionInteractiveState,
) -> Option<String> {
    let window = session.effective_context_window()? as u64;
    crate::output::fmt::context_gauge_text(state.last_turn_input_tokens, window)
}

/// Palette color for the context gauge percentage.
fn context_gauge_color(pct: u64, compact_at: u8) -> owo_colors::Rgb {
    let warn_threshold = (compact_at as u64).saturating_sub(15);
    if pct >= compact_at as u64 {
        palette::FAILED
    } else if pct >= warn_threshold {
        palette::AWAITING
    } else {
        palette::COMPLETE
    }
}

fn session_recent_prompt(session: &SessionRecord) -> Option<String> {
    session
        .runs
        .last()
        .map(|run| truncate_single_line(&run.prompt, 96))
}

fn session_pending_run_count(session: &SessionRecord) -> usize {
    session
        .runs
        .iter()
        .filter(|run| {
            run.completed_at.is_none()
                && session.active_run_id.as_deref() != Some(run.run_id.as_str())
        })
        .count()
}

struct RawModeGuard {
    enabled: bool,
}

impl RawModeGuard {
    fn new(enabled: bool) -> anyhow::Result<Self> {
        if enabled {
            terminal::enable_raw_mode()?;
        }
        Ok(Self { enabled })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.enabled {
            let _ = terminal::disable_raw_mode();
        }
    }
}

async fn archive(session_id: &str) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let _retention_lease = rupu_runtime::retention_lease::RetentionLease::for_legacy(&global)?;
    let (mut session, scope) = read_session(&global, session_id)?;
    if scope == SessionScope::Archived {
        anyhow::bail!("session {session_id} is already archived");
    }
    ensure_not_compacting(&global, scope, &session.session_id)?;
    if reconcile_stale_session(&mut session) {
        write_session(&global, scope, &session)?;
    }
    ensure_session_not_running(&session, "archive")?;
    leave_session_space(&global, scope, &session.session_id, "archived");
    move_session_owned_transcripts(&mut session, SessionScope::Archived)?;
    move_session_scope(
        &global,
        &session.session_id,
        SessionScope::Active,
        SessionScope::Archived,
    )?;
    session.archived_at = Some(Utc::now());
    write_session(&global, SessionScope::Archived, &session)?;
    println!("archived session {}", session.session_id);
    Ok(())
}

async fn restore(session_id: &str) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let _retention_lease = rupu_runtime::retention_lease::RetentionLease::for_legacy(&global)?;
    let (mut session, scope) = read_session(&global, session_id)?;
    if scope == SessionScope::Active {
        anyhow::bail!("session {session_id} is already active");
    }
    move_session_owned_transcripts(&mut session, SessionScope::Active)?;
    move_session_scope(
        &global,
        &session.session_id,
        SessionScope::Archived,
        SessionScope::Active,
    )?;
    session.archived_at = None;
    write_session(&global, SessionScope::Active, &session)?;
    println!("restored session {}", session.session_id);
    Ok(())
}

async fn delete(args: DeleteArgs) -> anyhow::Result<()> {
    if !args.force {
        anyhow::bail!("session delete requires --force");
    }
    let global = paths::global_dir()?;
    let _retention_lease = rupu_runtime::retention_lease::RetentionLease::for_legacy(&global)?;
    let (mut session, scope) = read_session(&global, &args.session_id)?;
    ensure_not_compacting(&global, scope, &session.session_id)?;
    if scope == SessionScope::Active && reconcile_stale_session(&mut session) {
        write_session(&global, scope, &session)?;
    }
    ensure_session_not_running(&session, "delete")?;
    delete_session_owned_artifacts(&session)?;
    let dir = session_dir(&global, scope, &session.session_id);
    if dir.exists() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("remove session dir {}", dir.display()))?;
    }
    println!("deleted session {}", session.session_id);
    Ok(())
}

async fn prune(args: PruneArgs, global_format: Option<OutputFormat>) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let report = rupu_runtime::sessions::prune_report(
        &global,
        args.older_than.as_deref(),
        args.dry_run,
        &mut |warning| eprintln!("{warning}"),
    )?;
    let csv_rows = report
        .rows
        .iter()
        .map(|row| SessionPruneCsvRow {
            session_id: row.session_id.clone(),
            scope: row.scope.clone(),
            status: row.status.clone(),
            updated_at: row.updated_at.clone(),
            action: row.action.clone(),
        })
        .collect();
    let output = SessionPruneOutput { report, csv_rows };
    report::emit_collection(global_format, &output)
}

#[derive(ClapArgs, Debug, Clone)]
pub struct HibernateArgs {
    /// Session id (`ses_<ULID>`), a unique prefix, or a codename.
    #[arg(
        add = ArgValueCompleter::new(active_session_ids),
        required_unless_present = "idle",
        conflicts_with = "idle"
    )]
    pub session_id: Option<String>,
    /// Release the worker of every active session that is idle; sessions
    /// that are busy, in `ask` mode or have no worker are skipped.
    #[arg(long)]
    pub idle: bool,
}

fn hibernate(args: HibernateArgs) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let Some(session_id) = args.session_id else {
        let mut released = 0usize;
        let mut skipped = 0usize;
        for id in session_ids_in_scope(&global, SessionScope::Active)? {
            match hibernate_session_in_place(&global, &id) {
                Ok(Hibernated::Released(pid)) => {
                    released += 1;
                    println!("hibernated session {id} (worker pid {pid})");
                }
                Ok(Hibernated::NoWorker) => skipped += 1,
                Err(error) => {
                    skipped += 1;
                    tracing::debug!(session_id = %id, error = %error, "not hibernated");
                }
            }
        }
        println!("hibernated {released} session(s); {skipped} skipped");
        return Ok(());
    };
    match hibernate_session_in_place(&global, &session_id)? {
        Hibernated::Released(pid) => {
            println!("hibernated session {session_id}: released worker pid {pid}")
        }
        Hibernated::NoWorker => {
            println!("session {session_id} has no running worker; nothing to release")
        }
    }
    Ok(())
}

/// What `rupu session hibernate` did to one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hibernated {
    /// The worker with this pid was released and asked to exit.
    Released(u32),
    /// The session had no running worker.
    NoWorker,
}

/// Why a session's worker may not be released now, or `None`.
fn hibernate_refusal(
    global: &Path,
    scope: SessionScope,
    session: &SessionRecord,
) -> anyhow::Result<Option<&'static str>> {
    if session.permission_mode == "ask" {
        return Ok(Some(
            "it runs in ask mode, and its next worker would need a fresh approval handoff",
        ));
    }
    if let Some(busy) = worker_busy_reason(global, scope, session)? {
        return Ok(Some(busy));
    }
    if queue_contents(&session_turn_queue_dir(global, scope, &session.session_id))?.pending {
        return Ok(Some("turns are queued"));
    }
    Ok(None)
}

/// Releases an idle session's worker (`rupu session hibernate`, the CP's
/// `POST /api/sessions/:id/hibernate`): under the worker lease, it clears
/// `worker_pid` / `active_pid` and asks the worker to exit. Status, queue and
/// message-space membership are untouched; the next send starts a worker.
/// Refusals read `cannot hibernate session <id>: <why>`.
fn hibernate_session_in_place(global: &Path, session_id: &str) -> anyhow::Result<Hibernated> {
    let (session, scope) = read_session(global, session_id)?;
    ensure_active_scope(scope, "session hibernate")?;
    ensure_not_compacting(global, scope, &session.session_id)?;
    let id = session.session_id;
    let _lease = acquire_worker_lease(global, scope, &id)?;
    // Read again under the lease: no sender can pick this worker meanwhile.
    let (mut session, _) = read_session(global, &id)?;
    if reconcile_stale_session(&mut session) {
        write_session(global, scope, &session)?;
    }
    if let Some(why) = hibernate_refusal(global, scope, &session)? {
        anyhow::bail!("cannot hibernate session {id}: {why}");
    }
    let Some(pid) = session
        .worker_pid
        .filter(|pid| *pid != std::process::id() && pid_is_running(*pid))
    else {
        return Ok(Hibernated::NoWorker);
    };
    // Released first: a worker that outlives the signal sees the session is
    // no longer its own and leaves on its next poll.
    release_worker_fields(&mut session, pid);
    write_session(global, scope, &session)?;
    let _ = terminate_pid(pid);
    Ok(Hibernated::Released(pid))
}

async fn stop(session_id: &str) -> anyhow::Result<()> {
    stop_session_in_place(&paths::global_dir()?, session_id)?;
    println!("stopped session {session_id}");
    Ok(())
}

/// The input-token count of the LAST turn recorded in a transcript — a single
/// turn's prompt size, not the run's cumulative total. Used to calibrate
/// compaction sizing to real tokens. A compaction summariser call's `Usage`
/// is skipped: its input is the whole pre-compaction history, not a turn's
/// prompt, and would mis-calibrate the next compaction.
fn last_turn_input_tokens(path: &Path) -> Option<u32> {
    let iter = JsonlReader::iter(path).ok()?;
    let mut last = None;
    for event in iter.flatten() {
        if let TranscriptEvent::Usage {
            input_tokens,
            purpose,
            ..
        } = event
        {
            if !is_compaction(purpose.as_deref()) {
                last = Some(input_tokens);
            }
        }
    }
    last
}

/// `Usage.purpose` of a context-compaction summariser call (as written by
/// `rupu_agent`'s runner): billed spend, but not an agent turn.
const COMPACTION_PURPOSE: &str = "compaction";

fn is_compaction(purpose: Option<&str>) -> bool {
    purpose == Some(COMPACTION_PURPOSE)
}

/// The transcript `Usage` event recording a compaction summariser call's
/// spend — the same shape the agent runner writes for an in-run compaction
/// (reasoning tokens billed as output), so every usage fold over the
/// transcript counts it as tokens, never as a turn.
fn compaction_usage_event(
    provider: &str,
    model: &str,
    usage: &rupu_providers::types::Usage,
) -> TranscriptEvent {
    TranscriptEvent::Usage {
        provider: provider.to_string(),
        model: model.to_string(),
        served_model: None,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens.saturating_add(usage.reasoning_tokens),
        cached_tokens: usage.cached_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cache_write_long_tokens: usage.cache_write_long_tokens,
        cache_write_unreported: usage.cache_write_unreported,
        purpose: Some(COMPACTION_PURPOSE.to_string()),
    }
}

/// Refuse a command that would write the session while a compaction of it
/// runs (`rupu_runtime::services::session_compaction`).
fn ensure_not_compacting(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
) -> anyhow::Result<()> {
    let dir = session_dir(global, scope, session_id);
    if let Some(m) = compaction::live(&dir, rupu_launch::proc::process_alive)? {
        anyhow::bail!(compaction::busy_message(session_id, &m));
    }
    Ok(())
}

/// `rupu session compact`: record the compaction (taking over the marker
/// the CP recorded as `compaction_id`), run it, then record how it ended.
/// Another live compaction of the session refuses it.
async fn compact(
    session_id: &str,
    window_override: Option<u32>,
    compaction_id: Option<String>,
) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let (session, scope) = read_session(&global, session_id)?;
    ensure_active_scope(scope, "session compact")?;
    let session_id = session.session_id.as_str();
    let dir = session_dir(&global, scope, session_id);
    let id = compaction_id.unwrap_or_else(compaction::new_id);
    if let compaction::Begin::Busy(m) = compaction::begin(
        &dir,
        &id,
        std::process::id(),
        rupu_launch::proc::own_start_stamp(),
        rupu_launch::proc::process_alive,
    )? {
        anyhow::bail!(compaction::busy_message(session_id, &m));
    }
    let result = crate::managed_compaction::run(
        &dir,
        &id,
        compact_recorded(&global, scope, session_id, window_override),
    )
    .await;
    let (outcome, detail) = match &result {
        Ok((outcome, detail)) => (*outcome, detail.clone()),
        Err(e) => (compaction::Outcome::Failed, format!("{e:#}")),
    };
    println!("{detail}");
    if let Err(e) = compaction::end(&dir, &id, Some((outcome, detail))) {
        tracing::warn!(session = session_id, error = %e, "could not record the compaction's end");
    }
    result.map(|_| ())
}

/// The compaction itself, with its marker held: the record is read now (no
/// other command writes the session while the marker is live), and the
/// compacted history is written only if the record is still byte-for-byte
/// what was read, under the session lock — else it is discarded.
async fn compact_recorded(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    window_override: Option<u32>,
) -> anyhow::Result<(compaction::Outcome, String)> {
    let global = global.to_path_buf();
    let record_path = session_record_path(&global, scope, session_id);
    let read_bytes = fs::read(&record_path)
        .with_context(|| format!("read session record {}", record_path.display()))?;
    let mut session = parse_session_record(&read_bytes)?;
    let mut effective_agent = session_agent_spec(&global, &session)?;
    let settings = rupu_runtime::session_settings::SessionSettings::read(&session_dir(
        &global, scope, session_id,
    ))?;
    let cfg_paths = paths::config_paths(
        &global,
        session.project_root.as_deref(),
        session
            .launch_dir
            .as_deref()
            .unwrap_or(&session.workspace_path),
    )?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    settings.validate_with_config(&cfg)?;
    let changed_model = settings.apply(&mut effective_agent);
    anyhow::ensure!(
        !changed_model || window_override.is_some(),
        "model override requires an explicit context window for compaction; pass --window <tokens>"
    );

    if session.status == SessionStatus::Running {
        anyhow::bail!(
            "cannot compact session {} while it is running; stop it first",
            session_id
        );
    }

    let compact_threshold = settings_compaction_threshold(&session, changed_model, window_override)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "session {} has no known input limit: its model limits are unknown \
                 (never resolved, or the provider exposes none) and the agent pins no \
                 contextWindowTokens; pass --window <tokens> (e.g. --window 1000000)",
                session_id
            )
        })?;

    if session.message_history.len() < 4 {
        return Ok((
            compaction::Outcome::NothingToCompact,
            format!(
                "nothing to compact: session {session_id} has fewer than 4 messages in history"
            ),
        ));
    }

    // Derive last_input_tokens from the most recent run, or fall back to a
    // chars/4 estimate so the calibration in compact_messages still works.
    let total_chars: usize = session
        .message_history
        .iter()
        .map(|m| {
            m.content
                .iter()
                .map(|b| match b {
                    rupu_providers::types::ContentBlock::Text { text } => text.len(),
                    rupu_providers::types::ContentBlock::ToolUse { name, input, .. } => {
                        name.len() + input.to_string().len()
                    }
                    rupu_providers::types::ContentBlock::ToolResult { content, .. } => {
                        content.len()
                    }
                    rupu_providers::types::ContentBlock::Reasoning { raw, .. } => {
                        // raw is what goes on the wire (thinking text + signature);
                        // text is only a display summary and is None when display
                        // is "omitted".
                        raw.to_string().len()
                    }
                    rupu_providers::types::ContentBlock::Unknown { .. }
                    | rupu_providers::types::ContentBlock::Fallback { .. } => 0,
                })
                .sum::<usize>()
        })
        .sum();

    // Calibrate sizing to a real SINGLE-turn input size, not a run's cumulative
    // `total_tokens_in` (which sums every turn/retry and badly over-estimates
    // tokens-per-char, making compaction far too aggressive). Read the last
    // Usage event from the most recent transcript; fall back to a dense-content
    // estimate (~0.5 tok/char) if no transcript usage is available.
    let latest_transcript = session
        .active_transcript_path
        .clone()
        .or_else(|| session.last_transcript_path.clone());
    let last_input_tokens: u32 = latest_transcript
        .as_deref()
        .and_then(last_turn_input_tokens)
        .filter(|&t| t > 0)
        .unwrap_or_else(|| (total_chars / 2).max(1) as u32);

    // Build the provider the same way the worker does.
    let resolver = crate::accounts::resolver_for(&cfg);

    let provider_config = provider_factory::ProviderConfig::for_agent(
        effective_agent
            .provider
            .as_deref()
            .unwrap_or(&session.provider_name),
        &cfg.providers,
        provider_factory::AgentProviderSettings {
            oauth_prefix: effective_agent.anthropic_oauth_prefix,
            prompt_cache: effective_agent.anthropic_prompt_cache,
        },
        Some(cfg.recovery.server_side_fallback),
    );
    // No run exists here: `rupu session compact` summarizes an existing
    // session's message history in place — it mints no run id, writes no
    // transcript, and isn't a step of any run in progress. This traffic
    // is deliberately not attributed to a ledger.
    let (_resolved_auth, mut provider) = provider_factory::build_for_provider_with_config(
        effective_agent
            .provider
            .as_deref()
            .unwrap_or(&session.provider_name),
        effective_agent.model.as_deref().unwrap_or(&session.model),
        effective_agent.auth,
        &resolver,
        &provider_config,
        Arc::new(rupu_netflow::NullSink),
    )
    .await?;

    let budget = rupu_agent::CompactionBudget::new(
        compact_threshold,
        session_compaction_caps(
            &cfg,
            effective_agent
                .provider
                .as_deref()
                .unwrap_or(&session.provider_name),
            effective_agent.model.as_deref().unwrap_or(&session.model),
        ),
    );
    match rupu_agent::compact_messages(
        &session.message_history,
        provider.as_mut(),
        effective_agent.model.as_deref().unwrap_or(&session.model),
        budget,
        last_input_tokens,
    )
    .await
    {
        Ok(Some(outcome)) => {
            for usage in &outcome.usage {
                record_offline_compaction_usage(
                    latest_transcript.as_deref(),
                    effective_agent
                        .provider
                        .as_deref()
                        .unwrap_or(&session.provider_name),
                    effective_agent.model.as_deref().unwrap_or(&session.model),
                    usage,
                );
            }
            for event in &outcome.notices {
                if let TranscriptEvent::Notice { kind, message } = event {
                    tracing::info!(session = %session_id, kind = %kind, "{message}");
                }
            }
            let summarized = outcome.summarized_messages;
            let mut messages = outcome.messages;
            let input = window_override.or(session.effective_context_window());
            let reattach = reattach_session_skills(&global, &session, &mut messages, input)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("compaction failed: re-attach the session's loaded skills: {e}")
                })?;
            if let Some((events, loaded)) = reattach {
                for event in &events {
                    if let TranscriptEvent::Notice { kind, message } = event {
                        tracing::info!(session = %session_id, kind = %kind, "{message}");
                    }
                }
                session.loaded_skills = loaded;
            }
            let before = session.message_history.len();
            session.message_history = messages;
            let after = session.message_history.len();
            // Compaction rewrites history in place with no transcript of its
            // own that reconstructs to the summarized result — the next
            // turn must seed inline, never reference a pre-compaction
            // transcript.
            session.history_source_transcript = None;
            session.updated_at = Utc::now();
            if !commit_if_unchanged(&global, scope, &session, &read_bytes)? {
                return Ok((
                    compaction::Outcome::Discarded,
                    format!(
                        "compaction of session {session_id} discarded: the session changed while \
                         it was summarized (its spend is still recorded)"
                    ),
                ));
            }
            Ok((
                compaction::Outcome::Compacted,
                format!(
                    "compacted session {session_id}: summarized {summarized} messages, history {before} → {after} messages"
                ),
            ))
        }
        Ok(None) => Ok((
            compaction::Outcome::NothingToCompact,
            "nothing to compact: history is too short or already compact".to_string(),
        )),
        Err(e) => {
            // A rejected or unfinished summary was still billed: record its
            // spend the same way a successful compaction's is, then surface
            // the reason.
            for usage in e.billed_usage() {
                record_offline_compaction_usage(
                    latest_transcript.as_deref(),
                    effective_agent
                        .provider
                        .as_deref()
                        .unwrap_or(&session.provider_name),
                    effective_agent.model.as_deref().unwrap_or(&session.model),
                    usage,
                );
            }
            anyhow::bail!("compaction failed: {e}");
        }
    }
}

/// What bounds a session's compaction summariser requests besides its
/// compaction threshold: `[compaction]` in the session's layered config, and
/// the long-context price boundary of the model the summary runs on, when the
/// built-in price table knows one (a request past it is billed at the long
/// rates as a whole).
fn session_compaction_caps(
    cfg: &rupu_config::Config,
    provider: &str,
    model: &str,
) -> rupu_agent::CompactionCaps {
    rupu_agent::CompactionCaps {
        summary_input_max_tokens: cfg.compaction.summary_input_cap(),
        price_tier_boundary: rupu_config::pricing::long_context_boundary(provider, model),
    }
}

/// An explicit window for a changed model cannot reuse the original model's
/// output headroom or learned compaction percentage. Keep its limits untouched
/// in the record so resetting the overrides restores the original behavior.
fn settings_compaction_threshold(
    session: &SessionRecord,
    changed_model: bool,
    window_override: Option<u32>,
) -> Option<u64> {
    if changed_model {
        rupu_providers::model_limits::ModelLimits::from_pins(
            window_override,
            None,
            session.compact_at_percent,
        )
        .compact_threshold()
    } else {
        session.compaction_threshold(window_override)
    }
}

/// Write `session` over its record only if the record on disk is still
/// `read_bytes` — what the caller read before a long operation — checked and
/// written under the session lock. `false` (nothing written) when anything
/// changed or removed it meanwhile.
fn commit_if_unchanged(
    global: &Path,
    scope: SessionScope,
    session: &SessionRecord,
    read_bytes: &[u8],
) -> anyhow::Result<bool> {
    let dir = session_dir(global, scope, &session.session_id);
    if !dir.is_dir() {
        return Ok(false);
    }
    let _lock = compaction::SessionLock::acquire(&dir)?;
    let now = fs::read(session_record_path(global, scope, &session.session_id)).ok();
    if now.as_deref() != Some(read_bytes) {
        return Ok(false);
    }
    write_session(global, scope, session)?;
    Ok(true)
}

/// Record an offline `rupu session compact`'s summariser spend. That command
/// mints no run of its own, so the spend is appended — as a
/// `purpose: compaction` `Usage` event, which no turn counter or context
/// calibration reads as a turn — to the transcript the compaction calibrated
/// from: the session's latest turn. Every usage fold over the session's
/// transcripts then counts it. With no transcript to attach it to, the spend
/// can't be recorded; say so rather than drop it silently.
fn record_offline_compaction_usage(
    transcript: Option<&Path>,
    provider: &str,
    model: &str,
    usage: &rupu_providers::types::Usage,
) {
    let event = compaction_usage_event(provider, model, usage);
    let written = transcript
        .filter(|path| path.is_file())
        .map(|path| {
            JsonlWriter::append(path)
                .and_then(|mut writer| {
                    writer.write(&event)?;
                    writer.flush()
                })
                .map_err(|e| format!("{}: {e}", path.display()))
        })
        .unwrap_or_else(|| Err("the session has no turn transcript".to_string()));
    if let Err(why) = written {
        eprintln!(
            "rupu: warning: compaction spend not recorded ({} in / {} out tokens): {why}",
            usage.input_tokens,
            usage.output_tokens.saturating_add(usage.reasoning_tokens)
        );
    }
}

/// Re-activate a session the operator previously stopped so it can take new
/// turns again. Attaching to a stopped session calls this: it flips
/// `Stopped` → `Idle` and clears the operator-stop marker, after which the
/// next turn spawns a fresh worker via [`ensure_session_worker`]. No-op
/// (returns `false`) for any non-stopped status, so it is safe to call on
/// every attach.
fn reactivate_stopped(session: &mut SessionRecord) -> bool {
    if session.status != SessionStatus::Stopped {
        return false;
    }
    session.status = SessionStatus::Idle;
    if session.last_error.as_deref() == Some("stopped by operator") {
        session.last_error = None;
    }
    session.updated_at = Utc::now();
    true
}

/// Record every participant of the session's message space as having left
/// with `status`: its agent stays joined between turns, and a stopped or
/// archived session takes none.
fn leave_session_space(global: &Path, scope: SessionScope, session_id: &str, status: &str) {
    let origin = rupu_runtime::assembly::Origin::SessionTurn {
        session_id: session_id.to_string(),
        session_dir: session_dir(global, scope, session_id),
    };
    let Some(space) = rupu_runtime::services::messaging::space_dir(global, &origin, "") else {
        return;
    };
    if let Err(e) = rupu_fleet::Bus::leave_all(&space, status) {
        tracing::warn!(
            session = session_id,
            error = %e,
            "could not record the session leaving its message space"
        );
    }
}

fn stop_session_in_place(global: &Path, session_id: &str) -> anyhow::Result<()> {
    let (mut session, scope) = read_session(global, session_id)?;
    ensure_active_scope(scope, "session stop")?;
    ensure_not_compacting(global, scope, &session.session_id)?;
    if reconcile_stale_session(&mut session) {
        write_session(global, scope, &session)?;
    }
    if let Some(pid) = session
        .active_pid
        .or(session.worker_pid)
        .filter(|pid| pid_is_running(*pid))
    {
        let _ = terminate_pid(pid);
    }
    // NOTE on `history_source_transcript`: below, `last_transcript_path` (a
    // UX pointer only) is promoted to the killed run's transcript, which may
    // carry only the runner prologue's `UserMessage` event with no matching
    // turn ever committed to `message_history`. `history_source_transcript`
    // is deliberately left untouched here — this function never mutates
    // `message_history`, so whatever it already pointed at (the transcript
    // of the last turn that actually completed and was folded into
    // `message_history`) is still exactly reconstructible into the current
    // `message_history` and remains a valid seed source for the next turn.
    leave_session_space(global, scope, session_id, "stopped");
    session.status = SessionStatus::Stopped;
    session.updated_at = Utc::now();
    session.last_error = Some("stopped by operator".into());
    session.last_run_id = session
        .active_run_id
        .clone()
        .or_else(|| session.last_run_id.clone());
    session.last_transcript_path = session
        .active_transcript_path
        .clone()
        .or_else(|| session.last_transcript_path.clone());
    session.active_run_id = None;
    session.active_transcript_path = None;
    session.active_pid = None;
    session.worker_pid = None;
    if let Some(run) = session
        .runs
        .last_mut()
        .filter(|run| run.completed_at.is_none())
    {
        run.completed_at = Some(Utc::now());
        run.status = Some(RunStatus::Aborted);
        run.error = Some("stopped by operator".into());
    }
    write_session(global, scope, &session)?;
    clear_session_live_usage(global, scope, session_id)?;
    clear_session_turn_queue(global, scope, session_id)?;
    Ok(())
}

fn cancel_active_turn(
    global: &Path,
    session_id: &str,
    printer: &mut crate::output::LineStreamPrinter,
) -> anyhow::Result<()> {
    let detail = cancel_active_turn_in_place(global, session_id)?;
    match detail {
        Some(run_id) => printer.sideband_event(
            crate::output::palette::Status::Awaiting,
            "cancel requested",
            Some(&run_id),
        ),
        None => printer.sideband_event(
            crate::output::palette::Status::Skipped,
            "no active turn",
            Some(session_id),
        ),
    }
    Ok(())
}

fn cancel_active_turn_in_place(global: &Path, session_id: &str) -> anyhow::Result<Option<String>> {
    let (session, scope) = read_session(global, session_id)?;
    ensure_active_scope(scope, "session cancel")?;
    let Some(run_id) = session.active_run_id else {
        return Ok(None);
    };
    rupu_runtime::session_cancel::request(
        &session_dir(global, scope, session_id),
        &run_id,
        rupu_launch::proc::process_alive,
    )?;
    Ok(Some(run_id))
}

/// How often a worker polls right after work, and once it has been idle for
/// [`WORKER_IDLE_AFTER`]: a send is picked up within the idle interval.
const WORKER_POLL_BUSY: std::time::Duration = std::time::Duration::from_millis(50);
const WORKER_POLL_IDLE: std::time::Duration = std::time::Duration::from_secs(1);
const WORKER_IDLE_AFTER: std::time::Duration = std::time::Duration::from_secs(2);
/// However quiet the files look, a worker re-reads its record and its queue
/// at least this often (pids it reconciles can die without a write).
const WORKER_FORCED_REFRESH: std::time::Duration = std::time::Duration::from_secs(10);

fn worker_poll_interval(idle_for: std::time::Duration) -> std::time::Duration {
    if idle_for < WORKER_IDLE_AFTER {
        WORKER_POLL_BUSY
    } else {
        WORKER_POLL_IDLE
    }
}

fn file_stamp(path: &Path) -> Option<rupu_runtime::file_cache::FileStamp> {
    fs::metadata(path)
        .ok()
        .map(|meta| rupu_runtime::file_cache::FileStamp::of(&meta))
}

/// What an idle worker knows of its session between polls: the record and
/// the queue are `stat`ed every poll and only re-read when their stamp
/// moved (a request added, claimed or cancelled renames inside the queue
/// directory, which moves its stamp). `session.json` holds the whole
/// conversation, so re-parsing it 20 times a second per idle worker is
/// what made a fleet of idle sessions burn CPU.
struct WorkerWatch {
    record_path: PathBuf,
    queue_dir: PathBuf,
    /// A stamp younger than this may hide a write in the same timestamp
    /// tick, so it is not trusted (see `rupu_runtime::file_cache`).
    settle: std::time::Duration,
    record: Option<WatchedRecord>,
    refreshed_at: std::time::Instant,
    /// The queue as of its last scan: its stamp then, and whether it held a
    /// request not yet claimed. `None` ⇒ scan.
    queue: Option<(Option<rupu_runtime::file_cache::FileStamp>, bool)>,
    queue_scanned_at: std::time::Instant,
    /// Times the record was parsed (a test hook).
    parses: u64,
}

struct WatchedRecord {
    stamp: Option<rupu_runtime::file_cache::FileStamp>,
    session: SessionRecord,
    scope: SessionScope,
}

impl WorkerWatch {
    fn new(global: &Path, session_id: &str, settle: std::time::Duration) -> Self {
        let now = std::time::Instant::now();
        Self {
            record_path: session_record_path(global, SessionScope::Active, session_id),
            queue_dir: session_turn_queue_dir(global, SessionScope::Active, session_id),
            settle,
            record: None,
            refreshed_at: now,
            queue: None,
            queue_scanned_at: now,
            parses: 0,
        }
    }

    fn settled(&self, stamp: &rupu_runtime::file_cache::FileStamp) -> bool {
        stamp.settled(std::time::SystemTime::now(), self.settle)
    }

    /// Brings the record up to date, re-reading (and reconciling) it only
    /// when `session.json` changed. `false` when the record is gone.
    fn refresh(&mut self, global: &Path, session_id: &str) -> anyhow::Result<bool> {
        let stamp = file_stamp(&self.record_path);
        if let (Some(stamp), Some(cached)) = (stamp, &self.record) {
            if cached.stamp == Some(stamp)
                && self.settled(&stamp)
                && self.refreshed_at.elapsed() < WORKER_FORCED_REFRESH
            {
                return Ok(true);
            }
        }
        // The stamp was taken before the read: a write landing in between
        // leaves a stamp that no longer matches, so the next poll re-reads.
        let (mut session, scope) = match read_session(global, session_id) {
            Ok(value) => value,
            Err(_) => {
                self.record = None;
                return Ok(false);
            }
        };
        self.parses += 1;
        ensure_active_scope(scope, "session _worker")?;
        if reconcile_stale_session(&mut session) {
            write_session(global, scope, &session)?;
        }
        self.record = Some(WatchedRecord {
            stamp,
            session,
            scope,
        });
        self.refreshed_at = std::time::Instant::now();
        Ok(true)
    }

    /// The record as of the last [`Self::refresh`] that returned `true`.
    fn current(&self) -> (&SessionRecord, SessionScope) {
        let record = self.record.as_ref().expect("refreshed session record");
        (&record.session, record.scope)
    }

    /// The record, owned; the next poll re-reads it.
    fn take(&mut self) -> SessionRecord {
        self.record
            .take()
            .expect("refreshed session record")
            .session
    }

    /// Forget both: after a turn, or a worker taking itself back.
    fn invalidate(&mut self) {
        self.record = None;
        self.queue = None;
    }

    /// `Some(stamp)` when the queue must be scanned — it changed, held a
    /// request last time (one fenced by managed admission can become
    /// claimable without any write), its stamp is too young to trust, or it
    /// is due — with the stamp to hand [`Self::queue_scanned`].
    fn queue_needs_scan(&self) -> Option<Option<rupu_runtime::file_cache::FileStamp>> {
        let stamp = file_stamp(&self.queue_dir);
        let quiet = match self.queue {
            Some((seen, pending)) => {
                !pending
                    && seen == stamp
                    && stamp.is_none_or(|stamp| self.settled(&stamp))
                    && self.queue_scanned_at.elapsed() < WORKER_FORCED_REFRESH
            }
            None => false,
        };
        (!quiet).then_some(stamp)
    }

    /// Records a scan that claimed nothing, `stamp` taken before it.
    fn queue_scanned(
        &mut self,
        stamp: Option<rupu_runtime::file_cache::FileStamp>,
    ) -> anyhow::Result<()> {
        let pending = queue_contents(&self.queue_dir)?.pending;
        self.queue = Some((stamp, pending));
        self.queue_scanned_at = std::time::Instant::now();
        Ok(())
    }

    /// Whether the last scan left a request unclaimed.
    fn queue_pending(&self) -> bool {
        self.queue.is_none_or(|(_, pending)| pending)
    }
}

/// The binary a worker runs: its path and mtime, both read at start.
struct WorkerBinary {
    path: Option<PathBuf>,
    started: Option<std::time::SystemTime>,
}

impl WorkerBinary {
    fn at_start() -> Self {
        let path = std::env::current_exe().ok();
        let started = path
            .as_deref()
            .and_then(|path| fs::metadata(path).ok()?.modified().ok());
        Self { path, started }
    }

    /// Whether the file this worker was started from has been replaced (an
    /// update): its mtime is no longer the one read at start. A file that
    /// can't be read now (mid-replace) is not taken as replaced.
    fn replaced(&self) -> bool {
        let (Some(path), Some(started)) = (&self.path, self.started) else {
            return false;
        };
        fs::metadata(path)
            .and_then(|meta| meta.modified())
            .is_ok_and(|now| now != started)
    }
}

/// Why an idle worker leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetireReason {
    /// The binary it runs was replaced: the next send starts the new one.
    NewerBinary,
    /// Idle past `[session].worker_idle_timeout_secs` (hibernation).
    IdleTimeout,
}

impl RetireReason {
    fn as_str(self) -> &'static str {
        match self {
            RetireReason::NewerBinary => "newer binary",
            RetireReason::IdleTimeout => "idle timeout",
        }
    }
}

/// Whether a worker that is between turns (nothing running, active or
/// queued — the caller's to check) should leave now. An `ask` session never
/// hibernates: its next worker needs a fresh approval handoff, which an
/// unattended send can't give.
fn retire_reason(
    session: &SessionRecord,
    binary_replaced: impl FnOnce() -> bool,
    idle_for: std::time::Duration,
    idle_timeout: Option<std::time::Duration>,
) -> Option<RetireReason> {
    if session.status == SessionStatus::Running || session.active_run_id.is_some() {
        return None;
    }
    if binary_replaced() {
        return Some(RetireReason::NewerBinary);
    }
    let hibernates = session.permission_mode != "ask";
    (hibernates && idle_timeout.is_some_and(|timeout| idle_for >= timeout))
        .then_some(RetireReason::IdleTimeout)
}

/// How [`retire_worker`] ended.
enum RetireOutcome {
    /// Not now: a sender holds the worker lease, or the session is busy.
    Deferred,
    /// A request landed as it let go: the worker took the session back.
    Retaken,
    /// Released: the worker exits holding this lease.
    Retired(SessionWorkerLease),
}

/// Clears the worker fields that name `worker_pid`.
fn release_worker_fields(session: &mut SessionRecord, worker_pid: u32) {
    if session.worker_pid == Some(worker_pid) {
        session.worker_pid = None;
    }
    if session.active_pid == Some(worker_pid) {
        session.active_pid = None;
    }
    session.updated_at = Utc::now();
}

/// The one way an idle worker leaves (a newer binary, hibernation): under
/// the worker lease — never waited for, a sender holding it is about to
/// queue a turn — and only while the session is still between turns, it
/// clears `worker_pid` (only if still its own) and `active_pid`, then looks
/// at the queue once more: a request that landed meanwhile (`released`
/// runs at that point, a test hook) makes it take the session back and
/// serve it. Status, queue and message-space membership are never touched,
/// so the session stays reachable and its next send starts a worker.
fn retire_worker(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    worker_pid: u32,
    released: impl FnOnce(),
) -> anyhow::Result<RetireOutcome> {
    let Some(lease) = SessionWorkerLease::try_acquire(&session_dir(global, scope, session_id))?
    else {
        return Ok(RetireOutcome::Deferred);
    };
    let (mut session, current) = read_session(global, session_id)?;
    if current != scope || session.worker_pid != Some(worker_pid) {
        // No longer this worker's session to release.
        return Ok(RetireOutcome::Retired(lease));
    }
    let queue_dir = session_turn_queue_dir(global, scope, session_id);
    if session.status == SessionStatus::Running
        || session.active_run_id.is_some()
        || queue_contents(&queue_dir)?.pending
    {
        return Ok(RetireOutcome::Deferred);
    }
    release_worker_fields(&mut session, worker_pid);
    write_session(global, scope, &session)?;
    released();
    if queue_contents(&queue_dir)?.pending {
        let (mut session, _) = read_session(global, session_id)?;
        match session.worker_pid {
            None => {
                session.worker_pid = Some(worker_pid);
                session.updated_at = Utc::now();
                write_session(global, scope, &session)?;
                return Ok(RetireOutcome::Retaken);
            }
            Some(pid) if pid == worker_pid => return Ok(RetireOutcome::Retaken),
            // Another worker took the session: it serves the request.
            Some(_) => {}
        }
    }
    Ok(RetireOutcome::Retired(lease))
}

async fn run_worker(args: RunWorkerArgs) -> anyhow::Result<()> {
    // Detach approval authority from inherited stdin before configuration,
    // logging, or any code that can spawn another process.
    #[cfg(unix)]
    if args.approval_channel {
        crate::session_approval_channel::accept_start()?;
    }
    // `log_level` from config is the `RUPU_LOG` fallback here too — a session
    // worker is a long-lived daemon whose log file is the only place its
    // internals surface (ISSUES.md I-14).
    let worker_cfg = crate::cmd::update::load_cli_config();
    crate::logging::init_to_file(worker_cfg.log_level.as_deref());

    let global = paths::global_dir()?;
    let worker_pid = std::process::id();

    {
        let (mut session, scope) = read_session(&global, &args.session_id)?;
        ensure_active_scope(scope, "session _worker")?;
        if let Some(existing_pid) = session.worker_pid {
            if existing_pid != worker_pid && pid_is_running(existing_pid) {
                return Ok(());
            }
        }
        session.worker_pid = Some(worker_pid);
        session.updated_at = Utc::now();
        write_session(&global, scope, &session)?;
    }

    #[cfg(unix)]
    if args.approval_channel {
        crate::session_approval_channel::bind_worker(&args.session_id).await?;
    }

    // Stamped now: on Linux `/proc/self/exe` reads `… (deleted)` once an
    // update replaces the file, so the path must be taken before that.
    let binary = WorkerBinary::at_start();
    let idle_timeout = worker_cfg.session.worker_idle_timeout();
    let mut watch = WorkerWatch::new(&global, &args.session_id, rupu_runtime::file_cache::SETTLE);
    let mut last_work = std::time::Instant::now();
    // Held from a retirement until this process exits, so no sender can
    // hand a turn to a worker on its way out (see `SessionWorkerLease`).
    let mut _retired: Option<SessionWorkerLease> = None;

    loop {
        if !watch.refresh(&global, &args.session_id)? {
            break;
        }
        let (session, scope) = watch.current();
        if session.worker_pid != Some(worker_pid) {
            break;
        }
        #[cfg(unix)]
        if session.permission_mode == "ask" && !crate::session_approval_channel::worker_is_usable()
        {
            // The finished turn retains its failed/unknown evidence. Retire
            // this private capability; only a later explicit send may start
            // a new worker. Never requeue the already-claimed request.
            break;
        }
        let busy = session.status == SessionStatus::Running || session.active_run_id.is_some();
        if busy {
            last_work = std::time::Instant::now();
        }

        if let Some(stamp) = watch.queue_needs_scan() {
            if let Some((claimed, claimed_path)) =
                claim_next_session_turn_request(&global, scope, &args.session_id)?
            {
                let session = watch.take();
                work_claimed_turn(&global, scope, session, worker_pid, claimed, &claimed_path)
                    .await?;
                watch.invalidate();
                last_work = std::time::Instant::now();
                continue;
            }
            watch.queue_scanned(stamp)?;
        }

        let (session, scope) = watch.current();
        if !busy && !watch.queue_pending() {
            let reason = retire_reason(
                session,
                || binary.replaced(),
                last_work.elapsed(),
                idle_timeout,
            );
            if let Some(reason) = reason {
                match retire_worker(&global, scope, &args.session_id, worker_pid, || {})? {
                    RetireOutcome::Deferred => {}
                    RetireOutcome::Retaken => {
                        watch.invalidate();
                        last_work = std::time::Instant::now();
                        continue;
                    }
                    RetireOutcome::Retired(lease) => {
                        tracing::info!(
                            session_id = %args.session_id,
                            reason = reason.as_str(),
                            "session worker retiring; the next send starts a fresh one"
                        );
                        _retired = Some(lease);
                        break;
                    }
                }
            }
        }

        std::thread::sleep(worker_poll_interval(last_work.elapsed()));
    }

    if let Ok((mut session, scope)) = read_session(&global, &args.session_id) {
        if session.worker_pid == Some(worker_pid) {
            session.worker_pid = None;
            if session.active_pid == Some(worker_pid) {
                session.active_pid = None;
            }
            session.updated_at = Utc::now();
            let _ = write_session(&global, scope, &session);
        }
        let _ = clear_session_live_usage(&global, scope, &args.session_id);
    }
    Ok(())
}

/// Runs one claimed request as the session's worker (`worker_pid`): the
/// session shows the turn running, then, when the turn fails, failed with
/// its error. `claimed_path` is consumed either way.
async fn work_claimed_turn(
    global: &Path,
    scope: SessionScope,
    session: SessionRecord,
    worker_pid: u32,
    claimed: ClaimedTurn,
    claimed_path: &Path,
) -> anyhow::Result<()> {
    let context = claimed.execution_context(global)?;
    // Explicit None is important: the process that created this warm worker
    // does not own a later turn submitted by an unrelated CLI or service.
    rupu_runtime::managed_work::scope(
        context,
        work_claimed_turn_inner(global, scope, session, worker_pid, claimed, claimed_path),
    )
    .await
}

async fn work_claimed_turn_inner(
    global: &Path,
    scope: SessionScope,
    mut session: SessionRecord,
    worker_pid: u32,
    claimed: ClaimedTurn,
    claimed_path: &Path,
) -> anyhow::Result<()> {
    if let ClaimedTurn::Cancelled(request) = &claimed {
        return finish_cancelled_managed_turn(
            global,
            scope,
            &session.session_id,
            request,
            claimed_path,
        );
    }
    let session_id = session.session_id.clone();
    let run_id = claimed.run_id().to_owned();
    let transcript_path = claimed.transcript_path().to_path_buf();
    let mut owner_guard = claimed
        .managed_owner()
        .map(|stamp| {
            rupu_runtime::managed_work::Context::from_stamp(global, stamp)?.lock_owner(stamp)
        })
        .transpose()?;
    if let (Some(owner), ClaimedTurn::Request(request)) = (owner_guard.as_mut(), &claimed) {
        if owner.ensure_open().is_err() || owner.cancel_requested() {
            // Claimed before the fence but not yet executing: no provider call
            // has occurred, so this exact request can still be safely aborted.
            finish_cancelled_managed_turn(global, scope, &session_id, request, claimed_path)?;
            owner.terminal("cancelled_before_execution")?;
            return Ok(());
        }
    }
    let (current, current_scope) = read_session(global, &session_id)?;
    anyhow::ensure!(current_scope == scope, "claimed session scope changed");
    session = current;
    session.status = SessionStatus::Running;
    session.updated_at = Utc::now();
    session.active_run_id = Some(run_id.clone());
    session.active_transcript_path = Some(transcript_path.clone());
    session.active_pid = Some(worker_pid);
    session.last_error = None;
    if let Some(run) = session.runs.iter_mut().find(|run| run.run_id == run_id) {
        run.pid = Some(worker_pid);
        run.transcript_path = transcript_path.clone();
    }
    write_session(global, scope, &session)?;
    drop(owner_guard);
    clear_session_live_usage(global, scope, &session_id)?;

    let result = match &claimed {
        ClaimedTurn::Request(request) if request.compact => {
            run_compact_request(global, scope, &session_id, request).await
        }
        ClaimedTurn::Request(request) => run_turn(request.turn_args(&session_id)).await,
        ClaimedTurn::Cancelled(_) => unreachable!("cancelled requests return before inference"),
        ClaimedTurn::Newer {
            version, prompt, ..
        } => refuse_newer_turn(&session, *version, &run_id, prompt, &transcript_path),
    };
    let _ = fs::remove_file(claimed_path);

    if let Err(err) = result {
        let (mut failed, scope) = read_session(global, &session_id)?;
        ensure_active_scope(scope, "session _worker")?;
        if failed.worker_pid == Some(worker_pid) {
            failed.status = SessionStatus::Failed;
            failed.updated_at = Utc::now();
            failed.active_run_id = None;
            failed.active_transcript_path = None;
            failed.active_pid = None;
            failed.last_run_id = Some(run_id.clone());
            failed.last_transcript_path = Some(transcript_path.clone());
            failed.last_error = Some(err.to_string());
            if let Some(run) = failed.runs.iter_mut().find(|run| run.run_id == run_id) {
                run.completed_at.get_or_insert(Utc::now());
                run.status.get_or_insert(RunStatus::Error);
                run.error.get_or_insert_with(|| err.to_string());
                run.transcript_path = transcript_path.clone();
            }
            write_session(global, scope, &failed)?;
        }
        let _ = clear_session_live_usage(global, scope, &session_id);
    }
    if let Some(owner) = claimed.managed_owner() {
        finish_owned_session_turn(global, &session_id, &run_id, owner).await?;
    }
    Ok(())
}

async fn finish_owned_session_turn(
    global: &Path,
    session_id: &str,
    run_id: &str,
    owner: &rupu_runtime::managed_work::OwnerStamp,
) -> anyhow::Result<()> {
    // A return from inference is not enough. Require the exact turn's
    // persisted terminal status before closing its ownership journal entry.
    let (record, _) = read_session(global, session_id)?;
    if let Some(terminal) = record
        .runs
        .iter()
        .find(|run| run.run_id == run_id && run.managed_owner.as_ref() == Some(owner))
        .and_then(|run| run.status)
    {
        let outcome = match terminal {
            RunStatus::Ok => "completed",
            RunStatus::Error => "failed",
            RunStatus::Aborted => "cancelled",
        };
        rupu_runtime::managed_work::Context::from_stamp(global, owner)?
            .finish_observed(owner, outcome)
            .await?;
    }
    Ok(())
}

/// Project a proven pending cancellation without entering inference or touching
/// another active run. The tombstone is consumed only after this write succeeds.
fn finish_cancelled_managed_turn(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    request: &SessionTurnRequest,
    claimed_path: &Path,
) -> anyhow::Result<()> {
    let owner = request
        .managed_owner
        .as_ref()
        .context("cancelled turn lacks managed owner")?;
    let (mut session, recorded_scope) = read_session(global, session_id)?;
    anyhow::ensure!(recorded_scope == scope, "cancelled session scope changed");
    let run = session
        .runs
        .iter_mut()
        .find(|run| run.run_id == request.run_id)
        .context("cancelled turn record is missing")?;
    anyhow::ensure!(
        run.managed_owner.as_ref() == Some(owner),
        "cancelled turn owner changed"
    );
    anyhow::ensure!(
        run.status.is_none() || run.status == Some(RunStatus::Aborted),
        "cancelled turn is already terminal with another outcome"
    );
    run.status = Some(RunStatus::Aborted);
    run.completed_at.get_or_insert_with(Utc::now);
    run.error = Some("Cancelled before execution".to_owned());
    if session.active_run_id.as_deref() == Some(request.run_id.as_str()) {
        session.active_run_id = None;
        session.active_transcript_path = None;
        session.active_pid = None;
        session.status = SessionStatus::Idle;
    }
    session.updated_at = Utc::now();
    write_session(global, scope, &session)?;
    fs::remove_file(claimed_path)?;
    Ok(())
}

/// Fails a turn a newer rupu queued, with a transcript that says how to
/// get a worker that can run it: `session stop` ends this one, and the
/// next send starts one from the rupu on `PATH`.
fn refuse_newer_turn(
    session: &SessionRecord,
    version: u32,
    run_id: &str,
    prompt: &str,
    transcript_path: &Path,
) -> anyhow::Result<()> {
    let refusal = format!(
        "this turn was queued by a newer rupu (turn request version {version}); restart the \
         session worker: rupu session stop {}",
        session.session_id
    );
    let customer = session.customer.clone().flatten();
    let error = rupu_agent::record_unstarted_run(
        rupu_agent::UnstartedRun {
            launch_args: &[],
            transcript_path,
            run_id,
            workspace_id: &session.workspace_id,
            agent: &session.agent_name,
            provider: &session.provider_name,
            model: &session.model,
            mode: PermissionMode::parse(&session.permission_mode)
                .unwrap_or(PermissionMode::Readonly),
            codename: session.codename.as_deref(),
            customer: customer.as_deref(),
            system_prompt: Some(&session.agent_system_prompt),
            prompt: &rupu_agent::UserTurn::new(prompt),
            launch_skills: &[],
            launch_preload_skills: &[],
        },
        rupu_providers::ProviderError::Preflight(refusal),
    );
    Err(error.into())
}

/// One exact turn's two cancellation transports share the same token. The
/// durable managed marker closes the gap between dequeue and advertising the
/// regular session cancellation file; it also covers queued compaction, which
/// does not pass through RunAssembler's managed-agent watcher.
struct SessionTurnCancellation {
    token: tokio_util::sync::CancellationToken,
    _turn: rupu_runtime::session_cancel::TurnCancellation,
    managed_monitor: Option<tokio::task::JoinHandle<()>>,
}

impl SessionTurnCancellation {
    fn start(
        global: &Path,
        scope: SessionScope,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<Self> {
        let watch =
            if let Some(context) = rupu_runtime::managed_work::Context::current()? {
                anyhow::ensure!(
                    context.global_dir == global.canonicalize()?,
                    "managed session cancellation addresses another storage scope"
                );
                let owner = context
                    .owner_stamp()?
                    .context("managed session turn has no exact ownership")?;
                anyhow::ensure!(
                    matches!(owner.kind.as_str(), "session_turn" | "session_compaction")
                        && owner.target == format!("{session_id}/{run_id}"),
                    "managed session cancellation does not match this turn"
                );
                let (record, recorded_scope) = read_session(global, session_id)?;
                anyhow::ensure!(
                    recorded_scope == scope
                        && record.runs.iter().any(|run| run.run_id == run_id
                            && run.managed_owner.as_ref() == Some(&owner)),
                    "managed session cancellation owner differs from the recorded turn"
                );
                Some(context.cancellation_watch(&owner)?)
            } else {
                None
            };
        let pre_cancelled = watch
            .as_ref()
            .map(|watch| watch.is_requested())
            .transpose()?
            .unwrap_or(false);
        let turn = rupu_runtime::session_cancel::TurnCancellation::start(
            &session_dir(global, scope, session_id),
            run_id,
            std::process::id(),
            rupu_launch::proc::own_start_stamp(),
        )?;
        let token = turn.token.clone();
        if pre_cancelled {
            token.cancel();
        }
        let managed_monitor = watch.map(|watch| {
            let signal = token.clone();
            tokio::spawn(async move {
                loop {
                    match watch.is_requested() {
                        Ok(true) => { signal.cancel(); break; }
                        Ok(false) => (),
                        Err(error) => {
                            // Loss of the cancellation authority is not
                            // permission to continue spending on this turn.
                            tracing::warn!(error = %error, "managed session cancellation observation failed");
                            signal.cancel();
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        });
        Ok(Self {
            token,
            _turn: turn,
            managed_monitor,
        })
    }
}

impl Drop for SessionTurnCancellation {
    fn drop(&mut self) {
        if let Some(monitor) = &self.managed_monitor {
            monitor.abort();
        }
    }
}

/// Execute an on-demand compaction pseudo-turn in the worker.
///
/// Builds the provider, calls `rupu_agent::compact_messages`, writes a
/// minimal transcript (RunStart → AssistantDelta → RunComplete), updates
/// `session.message_history`, and returns the session to `Idle`. The TUI
/// renders the transcript exactly like a regular turn.
async fn run_compact_request(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    request: &SessionTurnRequest,
) -> anyhow::Result<()> {
    let cancellation = SessionTurnCancellation::start(global, scope, session_id, &request.run_id)?;
    let (mut session, _scope) = read_session(global, session_id)?;
    let mut effective_agent = session_agent_spec(global, &session)?;
    let settings = rupu_runtime::session_settings::SessionSettings::read(&session_dir(
        global, scope, session_id,
    ))?;
    let cfg_paths = paths::config_paths(
        global,
        session.project_root.as_deref(),
        session
            .launch_dir
            .as_deref()
            .unwrap_or(&session.workspace_path),
    )?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    settings.validate_with_config(&cfg)?;
    anyhow::ensure!(
        !settings.apply(&mut effective_agent),
        "compact a model-overridden session with `session compact --window <tokens>`"
    );

    // Load config for the same reason the turn path does: a compaction call is
    // a real provider call and must honor `[providers.<name>]` tuning
    // (ISSUES.md I-9…I-12). It also picks the compaction provider's
    // accounts, so a failed load (a dangling customer assignment, a
    // malformed layer) fails the request — the worker marks the session
    // failed with the reason — rather than compacting on the global config.
    let resolver = crate::accounts::resolver_for(&cfg);
    // This request's customer: the directory's assignment now, which is
    // what the pseudo-turn transcript records and the session record shows.
    // Persisted now, before the request runs, so one that fails before its
    // finalize still leaves the record showing it (re-read first, as the
    // turn path does, so a concurrent write is not clobbered).
    session.customer = Some(cfg_paths.customer_slug.clone());
    persist_session_customer(global, session_id, &session.customer)?;

    paths::ensure_dir(&session.transcripts_dir)?;

    // Netflow capture for this compaction run. Built here, before the
    // provider below, and per-request (never once for the whole session
    // worker) — a compaction request is its own run (`request.run_id` /
    // `request.transcript_path`, RunStart/RunComplete below), so its sink
    // must not outlive it. See `crate::netflow_sink::for_run`'s doc
    // comment for the "one sink per run, never per daemon" rule.
    // A session tees into no coordinator stream (spec 2026-10-14 remote
    // netflow transport §N1: `SessionTurn` is never a placed root).
    let netflow = crate::netflow_sink::for_run(
        global,
        session.project_root.as_deref(),
        &request.run_id,
        &request.transcript_path,
        None,
    );
    let netflow_sink = netflow.sink.clone();
    let body: anyhow::Result<()> = async {

        let provider_config = provider_factory::ProviderConfig::for_agent(
            &session.provider_name,
            &cfg.providers,
            provider_factory::AgentProviderSettings {
                oauth_prefix: session.anthropic_oauth_prefix,
                prompt_cache: session.anthropic_prompt_cache,
            },
            Some(cfg.recovery.server_side_fallback),
        );
        let (_resolved_auth, mut provider) = provider_factory::build_for_provider_with_config(
            &session.provider_name,
            &session.model,
            session.auth_mode,
            &resolver,
            &provider_config,
            netflow_sink,
        )
        .await?;

        // Determine the mode string for the transcript RunStart event.
        let run_mode = match session.permission_mode.as_str() {
            "ask" => RunMode::Ask,
            "readonly" => RunMode::Readonly,
            _ => RunMode::Bypass,
        };

        let mut writer = JsonlWriter::create(&request.transcript_path)?;
        let started_at = Utc::now();
        writer.write(&TranscriptEvent::RunStart {
            run_id: request.run_id.clone(),
            workspace_id: session.workspace_id.clone(),
            agent: session.agent_name.clone(),
            provider: session.provider_name.clone(),
            model: session.model.clone(),
            started_at,
            mode: run_mode,
            // TODO(Task 2, transcript fidelity plan 1): schema/system_prompt.
            schema: None,
            system_prompt: None,
            codename: None,
            customer: session.customer.clone(),
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        })?;
        writer.flush()?;

        // Guard: too few messages or no input limit known — nothing to compact.
        let compact_threshold = match session.compaction_threshold(None) {
            Some(t) => t,
            None => {
                let msg = "[compact skipped: this session's model limits are unknown and it has no contextWindowTokens]".to_string();
                writer.write(&TranscriptEvent::AssistantDelta {
                    content: msg.clone(),
                })?;
                writer.write(&TranscriptEvent::RunComplete {
                    run_id: request.run_id.clone(),
                    status: RunStatus::Ok,
                    total_tokens: 0,
                    duration_ms: (Utc::now() - started_at).num_milliseconds().max(0) as u64,
                    error: None,
                    outcome: None,
                })?;
                writer.flush()?;
                finalize_compact_run(
                    global,
                    scope,
                    session_id,
                    &mut session,
                    request,
                    &started_at,
                    RunStatus::Ok,
                    None,
                )?;
                return Ok(());
            }
        };

        if session.message_history.len() < 4 {
            let msg = "[compact skipped: fewer than 4 messages in history]".to_string();
            writer.write(&TranscriptEvent::AssistantDelta { content: msg })?;
            writer.write(&TranscriptEvent::RunComplete {
                run_id: request.run_id.clone(),
                status: RunStatus::Ok,
                total_tokens: 0,
                duration_ms: (Utc::now() - started_at).num_milliseconds().max(0) as u64,
                error: None,
                outcome: None,
            })?;
            writer.flush()?;
            finalize_compact_run(
                global,
                scope,
                session_id,
                &mut session,
                request,
                &started_at,
                RunStatus::Ok,
                None,
            )?;
            return Ok(());
        }

        // Derive last_input_tokens the same way the CLI `compact` command does.
        let total_chars: usize = session
            .message_history
            .iter()
            .map(|m| {
                m.content
                    .iter()
                    .map(|b| match b {
                        rupu_providers::types::ContentBlock::Text { text } => text.len(),
                        rupu_providers::types::ContentBlock::ToolUse { name, input, .. } => {
                            name.len() + input.to_string().len()
                        }
                        rupu_providers::types::ContentBlock::ToolResult { content, .. } => {
                            content.len()
                        }
                        rupu_providers::types::ContentBlock::Reasoning { raw, .. } => {
                            // raw is what goes on the wire (thinking text + signature);
                            // text is only a display summary and is None when display
                            // is "omitted".
                            raw.to_string().len()
                        }
                        rupu_providers::types::ContentBlock::Unknown { .. }
                        | rupu_providers::types::ContentBlock::Fallback { .. } => 0,
                    })
                    .sum::<usize>()
            })
            .sum();
        let last_input_tokens: u32 = session
            .active_transcript_path
            .as_ref()
            .or(session.last_transcript_path.as_ref())
            .and_then(|p| last_turn_input_tokens(p))
            .filter(|&t| t > 0)
            .unwrap_or_else(|| (total_chars / 2).max(1) as u32);

        let before = session.message_history.len();
        // The summary, with the session's loaded skills put back; a re-attach
        // that can't read the skills fails the request like a failed summary,
        // leaving the history as it was.
        let budget = rupu_agent::CompactionBudget::new(
            compact_threshold,
            session_compaction_caps(&cfg, &session.provider_name, &session.model),
        );
        let mut billed = Vec::new();
        let summary = tokio::select! {
            biased;
            _ = cancellation.token.cancelled() => None,
            result = Box::pin(rupu_agent::compact_messages_tracked(
                &session.message_history, provider.as_mut(), &session.model,
                budget, last_input_tokens, &mut billed,
            )) => Some(result),
        };
        // Every summariser pass made is billed, whether the compaction is
        // kept, rejected or cancelled: record each in this pseudo-run's own
        // transcript (as a `purpose: compaction` usage, never a turn).
        for usage in &billed {
            writer.write(&compaction_usage_event(
                &session.provider_name,
                &session.model,
                usage,
            ))?;
        }
        let summary = match summary {
            Some(summary) => summary,
            None => {
                writer.write(&TranscriptEvent::RunComplete {
                    run_id: request.run_id.clone(), status: RunStatus::Aborted,
                    total_tokens: 0, duration_ms: (Utc::now() - started_at).num_milliseconds().max(0) as u64,
                    error: Some("turn cancelled by operator".into()), outcome: None,
                })?;
                writer.flush()?;
                finalize_compact_run(global, scope, session_id, &mut session, request,
                    &started_at, RunStatus::Aborted, Some("turn cancelled by operator".into()))?;
                return Ok(());
            }
        };
        let compacted = match summary {
            Ok(Some(outcome)) => {
                for event in &outcome.notices {
                    writer.write(event)?;
                }
                let summarized = outcome.summarized_messages;
                let mut messages = outcome.messages;
                let input = session.effective_context_window();
                match reattach_session_skills(global, &session, &mut messages, input).await {
                    Ok(reattach) => Ok(Some((summarized, messages, reattach))),
                    Err(e) => Err(format!("re-attach the session's loaded skills: {e}")),
                }
            }
            Ok(None) => Ok(None),
            // Its billed passes were recorded above.
            Err(e) => Err(e.to_string()),
        };
        match compacted {
            Ok(Some((summarized, messages, reattach))) => {
                if let Some((events, loaded)) = reattach {
                    for event in &events {
                        writer.write(event)?;
                    }
                    session.loaded_skills = loaded;
                }
                session.message_history = messages;
                // Same reasoning as the offline `rupu session compact` path: the
                // compaction pseudo-transcript this function writes does NOT
                // reconstruct to the summarized history (it replays to an empty
                // conversation), so the next turn must never reference it.
                session.history_source_transcript = None;
                let after = session.message_history.len();
                let content = format!(
                    "[context compacted: summarized {} messages; {} → {} kept]\n",
                    summarized, before, after
                );
                writer.write(&TranscriptEvent::AssistantDelta { content })?;
                writer.write(&TranscriptEvent::RunComplete {
                    run_id: request.run_id.clone(),
                    status: RunStatus::Ok,
                    total_tokens: 0,
                    duration_ms: (Utc::now() - started_at).num_milliseconds().max(0) as u64,
                    error: None,
                    outcome: None,
                })?;
                writer.flush()?;
                finalize_compact_run(
                    global,
                    scope,
                    session_id,
                    &mut session,
                    request,
                    &started_at,
                    RunStatus::Ok,
                    None,
                )?;
            }
            Ok(None) => {
                writer.write(&TranscriptEvent::AssistantDelta {
                    content: "[compact: history is too short or already compact]\n".to_string(),
                })?;
                writer.write(&TranscriptEvent::RunComplete {
                    run_id: request.run_id.clone(),
                    status: RunStatus::Ok,
                    total_tokens: 0,
                    duration_ms: (Utc::now() - started_at).num_milliseconds().max(0) as u64,
                    error: None,
                    outcome: None,
                })?;
                writer.flush()?;
                finalize_compact_run(
                    global,
                    scope,
                    session_id,
                    &mut session,
                    request,
                    &started_at,
                    RunStatus::Ok,
                    None,
                )?;
            }
            Err(err_str) => {
                writer.write(&TranscriptEvent::RunComplete {
                    run_id: request.run_id.clone(),
                    status: RunStatus::Error,
                    total_tokens: 0,
                    duration_ms: (Utc::now() - started_at).num_milliseconds().max(0) as u64,
                    error: Some(err_str.clone()),
                    outcome: None,
                })?;
                writer.flush()?;
                finalize_compact_run(
                    global,
                    scope,
                    session_id,
                    &mut session,
                    request,
                    &started_at,
                    RunStatus::Error,
                    Some(err_str),
                )?;
            }
        }

        Ok(())
    }
    .await;
    netflow.finish().await;
    body
}

/// Update session bookkeeping after a compact pseudo-turn completes.
// Args are independent bookkeeping inputs; bundling into a params struct is a
// real refactor with behavior risk, out of scope for a toolchain-pin sweep (I-5).
#[allow(clippy::too_many_arguments)]
fn finalize_compact_run(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    session: &mut SessionRecord,
    request: &SessionTurnRequest,
    started_at: &DateTime<Utc>,
    status: RunStatus,
    error: Option<String>,
) -> anyhow::Result<()> {
    // Re-read the session so we pick up any concurrent writes (mirror of the
    // normal run_turn pattern).
    let (mut s, _scope) = read_session(global, session_id)?;
    s.updated_at = Utc::now();
    s.active_run_id = None;
    s.active_transcript_path = None;
    s.active_pid = None;
    s.last_run_id = Some(request.run_id.clone());
    s.last_transcript_path = Some(request.transcript_path.clone());
    // Persist compacted message history, and the loaded skills it carries.
    s.message_history = session.message_history.clone();
    s.loaded_skills = session.loaded_skills.clone();
    // Mirror `session.history_source_transcript` (cleared above on the
    // compacting branch, unchanged otherwise) onto the freshly re-read `s`
    // — otherwise `s`'s on-disk value would survive this write untouched
    // and could keep referencing a transcript that no longer matches the
    // history just persisted above.
    s.history_source_transcript = session.history_source_transcript.clone();
    s.customer = session.customer.clone();
    s.status = if matches!(status, RunStatus::Ok | RunStatus::Aborted) {
        SessionStatus::Idle
    } else {
        SessionStatus::Failed
    };
    s.last_error = error.clone();
    let duration_ms = Utc::now()
        .signed_duration_since(*started_at)
        .num_milliseconds()
        .max(0) as u64;
    if let Some(run) = s.runs.iter_mut().find(|r| r.run_id == request.run_id) {
        run.completed_at = Some(Utc::now());
        run.status = Some(status);
        run.duration_ms = duration_ms;
        run.transcript_path = request.transcript_path.clone();
        if let Some(e) = &error {
            run.error = Some(e.clone());
        }
    }
    write_session(global, scope, &s)?;
    Ok(())
}

/// The skills a session starts with (spec 2026-10-12 §5.1): the agent's
/// keys and `session start --skill` / `--preload-skill` (reason
/// `session`), resolved once against the session's layers. Returns the
/// frozen set and the skills section every turn sends; both empty when the
/// session has none.
async fn freeze_session_skills(
    global: &Path,
    project_root: Option<&Path>,
    agent: &rupu_agent::AgentSpec,
    skills: Vec<String>,
    preload_skills: Vec<String>,
) -> anyhow::Result<(Vec<rupu_skills::FrozenSkill>, Option<String>)> {
    let overrides = rupu_runtime::assembly::Overrides {
        skills,
        preload_skills,
        ..Default::default()
    };
    let resolved = rupu_runtime::assembly::resolve_agent_skills(
        &skill_dirs(global, project_root),
        agent,
        &overrides,
        rupu_skills::SkillReason::Session,
    )
    .await?;
    Ok(resolved.map_or((Vec::new(), None), |r| (r.freeze(), r.prompt_section())))
}

/// A session's skill layers: global and the project's `.rupu`, the layers
/// a turn's assembler resolves skills in.
fn skill_dirs(global: &Path, project_root: Option<&Path>) -> rupu_skills::LayerDirs {
    rupu_skills::LayerDirs::for_layers(global, project_root.map(|p| p.join(".rupu")).as_deref())
}

/// Puts the session's loaded skills back into `messages`, a history its
/// compaction just rebuilt, the way a turn's own compaction does (spec
/// 2026-10-12 §6, [`rupu_agent::reattach_block`]): each at its current
/// version from the session's frozen set as installed now, most recently
/// loaded first, capped at a quarter of `input_tokens` (32 KiB when it is
/// unknown). Returns the events that record the re-attach and the loaded
/// set after it; nothing when no skill is loaded.
async fn reattach_session_skills(
    global: &Path,
    session: &SessionRecord,
    messages: &mut [Message],
    input_tokens: Option<u32>,
) -> anyhow::Result<Option<(Vec<TranscriptEvent>, Vec<rupu_agent::LoadedSkill>)>> {
    if session.loaded_skills.is_empty() || messages.is_empty() {
        return Ok(None);
    }
    let (skills, _missing) = rupu_runtime::assembly::resolve_frozen_skills(
        &skill_dirs(global, session.project_root.as_deref()),
        &session.skill_index,
    )
    .await?;
    let skills = skills.unwrap_or_default();
    let loaded = session.loaded_skills.clone();
    let cap = input_tokens.map_or(32 * 1024, |t| t as usize);
    let reattach =
        tokio::task::spawn_blocking(move || rupu_agent::reattach_block(&loaded, &skills, cap))
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
    Ok(reattach.map(|r| {
        let events = r.events();
        messages[0]
            .content
            .push(rupu_providers::types::ContentBlock::Text { text: r.block });
        (events, r.loaded)
    }))
}

/// Expand only this capability set, never the whole catalog. Legacy wildcard
/// declarations remain frozen without new reader authority; an actual settings
/// update can opt in exact new names, not implicitly expand another wildcard.
fn selected_session_reads(
    version: Option<u32>,
    declared: Option<&[String]>,
    settings: &rupu_runtime::session_settings::SessionSettings,
) -> Vec<String> {
    if !matches!(version, None | Some(1 | 2)) {
        return vec![];
    }
    [
        ("session.context", 1),
        ("session.workflows", 1),
        ("run.inspect", 1),
        ("run.netflows", 1),
        ("project.notes.list", 2),
        ("project.notes.read", 2),
    ]
    .into_iter()
    .filter(|(name, introduced)| {
        if version.is_some_and(|v| v >= *introduced) {
            declared.is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry.as_str() == *name
                        || entry == "*"
                        || entry.strip_suffix(".*").is_some_and(|namespace| {
                            name.strip_prefix(namespace)
                                .is_some_and(|rest| rest.starts_with('.'))
                        })
                })
            })
        } else {
            // Old frozen wildcards cannot acquire a newly introduced reader.
            // A deliberate settings revision may select its exact name.
            settings.revision > 0
                && settings
                    .tools
                    .as_ref()
                    .is_some_and(|entries| entries.iter().any(|entry| entry.as_str() == *name))
        }
    })
    .map(|(name, _)| name.to_owned())
    .collect()
}

/// The agent a session turn runs: the agent settings the session record
/// snapshotted at `session start` (its prompt, tools, provider, model and
/// pins), plus the fallback chain, which the record does not keep — each
/// turn re-reads it from the agent file in the same agent dirs `session
/// start` loaded it from. An agent that no longer loads (renamed, deleted,
/// broken frontmatter) gets no chain, and the turn uses the
/// `[recovery].fallbacks` table, the same as an agent that declares none.
/// Exact global conversations instead freeze their fallback chain at creation;
/// they never reread a name after selection.
/// Its skill keys are not read: the session's skills are the set `session
/// start` froze (`SessionRecord::skill_index`).
fn session_agent_spec(
    global: &Path,
    session: &SessionRecord,
) -> anyhow::Result<rupu_agent::AgentSpec> {
    let fallbacks = if let Some(exact) = &session.exact_global_agent {
        #[cfg(unix)]
        session_exact_agent::validate_record(session, exact)?;
        #[cfg(not(unix))]
        anyhow::bail!("exact global conversation unsupported on this platform");
        exact.fallbacks.clone()
    } else {
        session_agent_file(global, session).and_then(|f| f.fallbacks)
    };
    Ok(rupu_agent::AgentSpec {
        name: session.agent_name.clone(),
        description: session.description.clone(),
        provider: Some(session.provider_name.clone()),
        auth: session.auth_mode,
        model: Some(session.model.clone()),
        tools: session.agent_tools.clone(),
        max_turns: Some(session.max_turns),
        permission_mode: Some(session.permission_mode.clone()),
        anthropic_oauth_prefix: session.anthropic_oauth_prefix,
        anthropic_prompt_cache: session.anthropic_prompt_cache,
        effort: session.effort,
        context_window: session.context_window,
        output_format: session.output_format,
        output_schema: session.output_schema.clone(),
        anthropic_task_budget: session.anthropic_task_budget,
        anthropic_context_management: session.anthropic_context_management,
        anthropic_speed: session.anthropic_speed,
        cyber: session.cyber,
        thinking_display: session.thinking_display,
        dispatchable_agents: session.dispatchable_agents.clone(),
        dispatchable_workflows: session.dispatchable_workflows.clone(),
        messaging: session.messaging,
        concerns: session.concerns.clone(),
        max_tokens: session.max_tokens,
        context_window_tokens: session.context_window_tokens,
        compact_at_percent: session.compact_at_percent,
        findings_profile: session.findings_profile,
        skills: None,
        preload_skills: None,
        fallbacks,
        system_prompt: session.agent_system_prompt.clone(),
        raw: String::new(),
    })
}

/// The session agent's file as it is now (see [`session_agent_spec`]);
/// `None` when it no longer loads.
fn session_agent_file(global: &Path, session: &SessionRecord) -> Option<rupu_agent::AgentSpec> {
    let project_agents_parent = session.project_root.as_ref().map(|p| p.join(".rupu"));
    // Only the fallback chain is read here, so the agent's `tools:` aren't
    // checked: the turn's own grant does that.
    let loaded = if !session.builtin_harness
        && session.agent_name == rupu_agent::builtin::SESSION_AGENT_NAME
    {
        // A pre-harness session with the same name keeps its original disk
        // fallback semantics; it does not acquire the bundled root's policy.
        rupu_agent::load_agents(global, project_agents_parent.as_deref()).and_then(|agents| {
            agents
                .into_iter()
                .find(|a| a.name == session.agent_name)
                .ok_or_else(|| rupu_agent::AgentLoadError::NotFound(session.agent_name.clone()))
        })
    } else {
        rupu_agent::find_agent(
            global,
            project_agents_parent.as_deref(),
            &session.agent_name,
        )
    };
    match loaded {
        Ok(spec) => Some(spec),
        Err(e) => {
            // Loading one agent parses every file in the agent dirs, so a
            // broken file that is NOT this agent's also lands here: name the
            // file, not only the agent.
            let cause = match &e {
                rupu_agent::AgentLoadError::Parse { path, .. }
                | rupu_agent::AgentLoadError::Io { path, .. } => format!(
                    "agent file {path} in the agent dirs did not load (it need not be this \
                     agent's own file)"
                ),
                rupu_agent::AgentLoadError::NotFound(_) => {
                    "no agent by this name in the agent dirs".to_string()
                }
                // `find_agent` only parses, so neither arises here.
                rupu_agent::AgentLoadError::UnknownTool { .. }
                | rupu_agent::AgentLoadError::Skill { .. } => {
                    "the agent's `tools:` or skill keys do not resolve".to_string()
                }
            };
            tracing::warn!(
                agent = %session.agent_name,
                global_agents = %global.join("agents").display(),
                project_agents = ?project_agents_parent.as_ref().map(|p| p.join("agents")),
                error = %e,
                "{cause}; the turn uses the [recovery].fallbacks table"
            );
            None
        }
    }
}

// Keep the large turn state off the worker/caller stack. In particular, the
// cancellation path nests this future in join!/timeout on musl test threads.
fn run_turn(
    args: RunTurnArgs,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>> {
    Box::pin(run_turn_inner(args))
}

async fn run_turn_inner(args: RunTurnArgs) -> anyhow::Result<()> {
    // See `run_worker`: `log_level` is the `RUPU_LOG` fallback (I-14).
    let turn_cfg = crate::cmd::update::load_cli_config();
    crate::logging::init_to_file(turn_cfg.log_level.as_deref());

    let global = paths::global_dir()?;
    let (mut session, scope) = read_session(&global, &args.session_id)?;
    ensure_active_scope(scope, "session _run-turn")?;
    let prepared_notes = if let Some(notes) = &args.project_notes {
        validate_frozen_project_notes(&global, &session, notes)?;
        Some(
            rupu_agent::project_notes::PreparedProjectNotes::new(
                &args.session_id,
                &args.run_id,
                notes.clone(),
            )
            .map_err(anyhow::Error::msg)?,
        )
    } else {
        None
    };
    let cancellation =
        SessionTurnCancellation::start(&global, scope, &args.session_id, &args.run_id)?;
    let orchestration_dir = session_dir(&global, scope, &session.session_id);
    let orchestration =
        rupu_runtime::session_orchestration::SessionOrchestration::read(&orchestration_dir)?;

    // Freeze settings before this turn performs any external work.
    let settings = rupu_runtime::session_settings::SessionSettings::read(&session_dir(
        &global,
        scope,
        &session.session_id,
    ))?;
    let cfg_paths = paths::config_paths(
        &global,
        session.project_root.as_deref(),
        session
            .launch_dir
            .as_deref()
            .unwrap_or(&session.workspace_path),
    )?;
    let cfg = rupu_config::layer_files_locked(cfg_paths.layers())?;
    settings.validate_with_config(&cfg)?;

    #[cfg(unix)]
    let call_authorizer = if session.permission_mode == "ask" {
        let selection = settings.mcp.as_ref().or(session.mcp_tools.as_ref());
        let registry_fingerprint = if selection.is_some_and(|s| !s.tools.is_empty()) {
            Some(rupu_runtime::session_approvals::authority::fingerprint(
                &global,
                &rupu_config::mcp::Registry::load(&global)?,
            )?)
        } else {
            None
        };
        Some(crate::session_approval_channel::authorizer(
            rupu_tools::approval::ApprovalOwner {
                session_id: session.session_id.clone(),
                root_turn_run_id: args.run_id.clone(),
                run_id: args.run_id.clone(),
                parent_run_id: None,
                root_run_id: args.run_id.clone(),
                workspace_id: session.workspace_id.clone(),
                workspace_path: session.workspace_path.to_string_lossy().into_owned(),
                settings_revision: settings.revision,
                orchestration_revision: orchestration.revision,
                host_mcp_registry_fingerprint: registry_fingerprint,
            },
        )?)
    } else {
        None
    };
    #[cfg(not(unix))]
    let call_authorizer: Option<Arc<dyn rupu_tools::approval::CallAuthorizer>> = None;
    if let Some(authorizer) = &call_authorizer {
        authorizer.check_owner(&authorizer.root_owner()).await?;
    }

    let resolver = Arc::new(crate::accounts::resolver_for(&cfg));
    // This turn's customer, from the directory's assignment now (the strict
    // lookup above already failed a dangling one): recorded on the turn's
    // transcript and shown on the session record.
    let turn_customer = cfg_paths.customer_slug.clone();
    // Persist it now, before the turn runs: a turn that fails before its
    // finalize below must not leave the record showing the previous turn's
    // customer.
    session.customer = Some(turn_customer.clone());
    persist_session_customer(&global, &args.session_id, &session.customer)?;

    paths::ensure_dir(&session.transcripts_dir)?;
    let transcript_path = session
        .transcripts_dir
        .join(format!("{}.jsonl", args.run_id));

    // Netflow capture for this turn. Built PER TURN, never once at daemon
    // start — `rupu session`'s worker handles many turns across many
    // sessions in one long-lived process, and a sink built once here would
    // reintroduce exactly the "first turn wins" defect this plan removes.
    // Must be built before the SCM registry / provider below so both take
    // this turn's real sink rather than a `NullSink` placeholder.
    // A session tees into no coordinator stream (spec 2026-10-14 remote
    // netflow transport §N1: `SessionTurn` is never a placed root).
    let netflow = crate::netflow_sink::for_run(
        &global,
        session.project_root.as_deref(),
        &args.run_id,
        &transcript_path,
        None,
    );
    let netflow_sink = netflow.sink.clone();

    // Everything below that can fail via `?` is wrapped in this block so
    // the netflow-handle shutdown after it runs on BOTH the success and
    // failure paths (Finding 6, whole-branch review — `run.rs`'s
    // `run_inner` already solves exactly this with the identical shape,
    // for the identical reason: a failed run must still flush its
    // ledger). `run_turn` is a short-lived per-turn worker process that
    // may exit right after an early `?` return; without this, whatever
    // this turn's sink had buffered — including a `Dropped` accounting
    // line, which has no other way to reach disk — stays unflushed.
    let mut mcp_cleanup = None;
    let mcp_cleanup_slot = &mut mcp_cleanup;
    let body_result: anyhow::Result<()> = async move {
        let scm_registry = Arc::new(
            rupu_scm::Registry::discover(resolver.as_ref(), &cfg, netflow_sink.clone()).await,
        );

        // Process-wide subprocess-capture backend, warmed off the async
        // runtime (its first call blocks).
        let net_capture = crate::netflow_sink::net_capture(&cfg.netflow).await;
        // The engagement the session was started under, re-resolved against
        // its workspace each turn, like a resumed workflow run's.
        let mut findings = crate::findings_opts::base_options(&global, &cfg.findings);
        findings.engagement = crate::findings_opts::resolve_engagement(
            &global,
            &session.workspace_path,
            &session.engagement_profiles,
        )?;
        // The turn is assembled like every other run (W3): this turn's config,
        // registry, engagement and capture; the session record's agent
        // settings as its agent.
        let assembler = Arc::new(rupu_runtime::assembly::RunAssembler::new(
            rupu_runtime::assembly::AssemblyContext {
                global: global.clone(),
                project_root: session.project_root.clone(),
                config: cfg.clone(),
                customer: turn_customer.clone(),
                resolver: Arc::clone(&resolver),
                scm: Some(scm_registry),
                findings,
                net_capture: Some(net_capture),
                catalog: Some(Arc::new(rupu_orchestrator::FsCatalog::for_project_root(
                    &global,
                    session.project_root.as_deref(),
                ))),
            },
        ));
        let mut agent = session_agent_spec(&global, &session)?;
        workflow_context::append(&mut agent, &global, scope, &session)?;
        let model_overridden = settings.apply(&mut agent);
        let mcp_selection = settings
            .mcp
            .as_ref()
            .or(session.mcp_tools.as_ref())
            .cloned()
            .unwrap_or_default();
        let mcp_registry = if mcp_selection.tools.is_empty() {
            rupu_config::mcp::Registry::default()
        } else {
            rupu_config::mcp::Registry::load(&global)?
        };
        let mcp_tools = rupu_runtime::session_mcp::assemble(
            &mcp_registry,
            &rupu_mcp_client::HostCredentials::for_global(&global),
            &mcp_selection,
            rupu_runtime::session_mcp::Owner {
                run_id: args.run_id.clone(),
                workspace_id: session.workspace_id.clone(),
                workspace_path: session.workspace_path.clone(),
            },
            netflow_sink.clone(),
        )
        .await?;
        *mcp_cleanup_slot = Some(mcp_tools.cleanup());
        let tool_catalog = mcp_tools.catalog.clone();
        // Credential metadata may have changed while the clients connected.
        // Recheck the assembly-frozen authority before provider construction.
        if let Some(authorizer) = &call_authorizer {
            authorizer.check_owner(&authorizer.root_owner()).await?;
        }
        mcp_selection.append_to(&mut agent.tools);

        // The session's frozen skills as installed now, joined by the skills
        // the operator invoked in this turn (spec 2026-10-12 §5.2); one that
        // can't be given is reported and the turn runs without it. The skills
        // section is the one `session start` rendered, never re-rendered.
        // `refusal` fails the turn as a failed assembly would, below: skills
        // directories that can't be read, an invoked name the session holds
        // from the other layer, or nothing to send.
        let frozen: Vec<rupu_skills::FrozenSkill> = session
            .skill_index
            .iter()
            .chain(args.operator_skills.iter().filter(|f| {
                !session
                    .skill_index
                    .iter()
                    .any(|h| h.name == f.name && h.layer == f.layer)
            }))
            .cloned()
            .collect();
        let dirs = skill_dirs(&global, session.project_root.as_deref());
        let (skills, missing_skills, mut refusal) =
            match rupu_runtime::assembly::resolve_frozen_skills(&dirs, &frozen).await {
                Ok((skills, missing)) => (skills, missing, None),
                Err(e) => (None, Vec::new(), Some(e.to_string())),
            };
        if refusal.is_none() && !args.operator_skills.is_empty() {
            if let Err(conflict) = persist_operator_skills(
                &global,
                &args.session_id,
                &args.operator_skills,
                skills.as_deref(),
            )? {
                refusal = Some(format!("skills: {conflict}"));
            }
        }
        let (message, operator_loads) = if args.operator_skills.is_empty() || refusal.is_some() {
            (args.prompt.clone(), Vec::new())
        } else {
            let (skills, invoked, prompt) = (
                skills.clone(),
                args.operator_skills.clone(),
                args.prompt.clone(),
            );
            let turn = tokio::task::spawn_blocking(move || {
                rupu_agent::operator_turn(skills.as_deref(), &invoked, &prompt)
            })
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))?;
            if turn.0.is_empty() {
                refusal = Some(nothing_to_send(&args.operator_skills, &missing_skills));
            }
            turn
        };
        // The session's limits: the value stored by an earlier turn
        // (including any limit learned from an overflow error), else resolved
        // now — the first turn — through this turn's provider (spec
        // 2026-09-30 §6.5). A stored value with NO known side is a transient
        // first-turn failure (timeout, network blip), not an answer: the
        // assembler resolves again, a cache read unless stale.
        let overrides = rupu_runtime::assembly::Overrides {
            tool_ceiling: session.tool_ceiling.clone(),
            tool_ceiling_frozen_remote_names: session
                .mcp_tools
                .iter()
                .flat_map(|selection| &selection.tools)
                .map(|tool| tool.identity.local_name())
                .collect(),
            limits: if model_overridden {
                None
            } else {
                session.model_limits.clone()
            },
            skill_section: Some(session.skill_prompt.clone().unwrap_or_default()),
            ..Default::default()
        };
        if let Some(notes) = &args.project_notes {
            // Assembly can await external catalogs. Recheck the actual session
            // owner immediately before provider construction, preserving the
            // already accepted immutable note revisions.
            let (current, current_scope) = read_session(&global, &args.session_id)?;
            ensure_active_scope(current_scope, "session note dispatch")?;
            validate_frozen_project_notes(&global, &current, notes)?;
        }
        let prepared = assembler
            .prepare_provider(&agent, &overrides, netflow_sink.clone())
            .await?;

        let backend_id = "local_checkout".to_string();
        let worker_ctx =
            crate::cmd::workflow::default_execution_worker_context(WorkerKind::Cli, None);
        let worker_record = crate::cmd::workflow::upsert_worker_record(
            &global,
            &worker_ctx,
            &backend_id,
            &session.permission_mode,
            session.repo_ref.as_deref(),
        )?;

        let metadata = StandaloneRunMetadata {
            version: StandaloneRunMetadata::VERSION,
            run_id: args.run_id.clone(),
            session_id: Some(session.session_id.clone()),
            archived_at: None,
            workspace_path: canonicalize_if_exists(&session.workspace_path),
            project_root: session.project_root.clone(),
            repo_ref: session.repo_ref.clone(),
            issue_ref: session.issue_ref.clone(),
            backend_id,
            worker_id: Some(worker_record.worker_id.clone()),
            trigger_source: "session_turn".into(),
            target: session.target.clone(),
            workspace_strategy: session.workspace_strategy.clone(),
            pid: Some(std::process::id()),
        };
        write_metadata(
            &metadata_path_for_run(&session.transcripts_dir, &args.run_id),
            &metadata,
        )?;

        let codename = session.codename.clone().unwrap_or_else(|| {
            rupu_codename::derive_legacy(&session.session_id, Some(&session.agent_name))
        });

        // A session turn has no operator to prompt. An unreadable recorded
        // mode fails closed to readonly.
        let mode =
            PermissionMode::parse(&session.permission_mode).unwrap_or(PermissionMode::Readonly);
        let live_usage_state = Arc::new(Mutex::new(SessionLiveUsageWriterState::new(
            agent.provider.as_deref().unwrap_or(&session.provider_name),
            agent.model.as_deref().unwrap_or(&session.model),
        )));
        let live_usage_global = global.clone();
        let live_usage_session_id = args.session_id.clone();
        let live_usage_run_id = args.run_id.clone();
        let live_usage_state_cb = Arc::clone(&live_usage_state);
        let on_stream_event = Arc::new(move |event: StreamEvent| {
            let force = matches!(event, StreamEvent::UsageSnapshot(_));
            let Ok(mut state) = live_usage_state_cb.lock() else {
                return;
            };
            if !state.apply_event(&event) || !state.should_flush(force) {
                return;
            }
            if persist_session_live_usage_snapshot(
                &live_usage_global,
                scope,
                &live_usage_session_id,
                &live_usage_run_id,
                &state.usage,
            )
            .is_ok()
            {
                state.mark_persisted();
            }
        });

        // Reference the previous turn's transcript instead of re-embedding
        // `message_history` inline — the O(n²) dedup this field exists for
        // (see `UserTurn::seed_source`). Read `history_source_transcript`
        // (NOT `last_transcript_path`, which is a UX pointer updated
        // unconditionally — including on failed/stopped/crashed turns whose
        // transcript does not reconstruct to `message_history`). Only valid
        // when a prior turn actually left history in this exact state and
        // its transcript file is still on disk; otherwise fall back to an
        // inline seed (first turn, a pruned transcript, or any divergence).
        let seed_source = session
            .history_source_transcript
            .clone()
            .filter(|p| p.exists());

        // The turn's usage goes to the session's own ledger
        // (`<sessions>/<id>/usage.jsonl`), and its sub-agents' too.
        let origin = rupu_runtime::assembly::Origin::SessionTurn {
            session_id: session.session_id.clone(),
            session_dir: session_dir(&global, scope, &session.session_id),
        };
        let workspace = rupu_runtime::assembly::WorkspaceBinding {
            id: session.workspace_id.clone(),
            path: session.workspace_path.clone(),
        };
        // Children (`dispatch`): sub-agents anchor under `<runs>/<turn run
        // id>/sub/`, and every child is recorded in that dir's
        // `children.jsonl`. A turn's unjoined children are stopped when it
        // ends.
        let launcher = rupu_launch::Launchers::local(&global, &assembler.context().config)?
            .launcher(
                Arc::clone(&assembler),
                Arc::new(rupu_orchestrator::RunStore::new(global.join("runs"))),
                None,
                None,
            );
        // Scope readers to this exact turn. The frozen declaration still decides
        // whether any of these bodies are offered; providing a service adds no grant.
        let allowed_reads = selected_session_reads(
            session.scoped_reads_version,
            agent.tools.as_deref(),
            &settings,
        );
        let session_reads: Option<Arc<dyn rupu_tools::ports::SessionReadPort>> =
            if session.builtin_harness && !allowed_reads.is_empty() {
                let entries = skills.as_ref().map(|s| s.entries()).unwrap_or_default();
                Some(Arc::new(rupu_runtime::session_reads::SessionReads::new(
                    global.clone(),
                    rupu_runtime::session_reads::Owner {
                        session_id: session.session_id.clone(),
                        run_id: args.run_id.clone(),
                        workspace_id: session.workspace_id.clone(),
                        workspace_path: session.workspace_path.clone(),
                        project_root: session.project_root.clone(),
                        transcript_path: transcript_path.clone(),
                    },
                    rupu_runtime::session_reads::ContextSnapshot {
                        allowed_reads,
                        builtin_tools_preset: session.builtin_tools_preset.clone(),
                        permission_mode: mode.as_str().to_owned(),
                        declared_tools: agent.tools.clone(),
                        selected_skills: entries
                            .iter()
                            .map(|entry| format!("{}:{}", entry.skill.layer.as_str(), entry.name()))
                            .collect(),
                        preloaded_skills: entries
                            .iter()
                            .filter(|entry| entry.preload)
                            .map(|entry| format!("{}:{}", entry.skill.layer.as_str(), entry.name()))
                            .collect(),
                        settings_revision: settings.revision,
                        orchestration_revision: orchestration.revision,
                    },
                )?))
            } else {
                None
            };
        let launch = rupu_runtime::assembly::LaunchSpec {
            agent,
            origin,
            run_id: args.run_id.clone(),
            transcript_path: transcript_path.clone(),
            codename: Some(codename),
            prompt: rupu_agent::UserTurn {
                project_notes: prepared_notes,
                message,
                initial_messages: session.message_history.clone(),
                seed_source,
                turn_index_offset: session.total_turns,
                loaded_skills: session.loaded_skills.clone(),
                operator_loads,
                missing_skills,
                unseen_messages: session.unseen_messages.clone(),
                continue_prompt: None,
            },
            workspace,
            mode,
            ceiling: None,
            prompter: None,
            overrides,
            stream: rupu_agent::StreamOpts {
                no_stream: session.no_stream,
                suppress_stdout: true,
                on_stream_event: Some(on_stream_event),
            },
            hooks: Default::default(),
            pause: Some(cancellation.token.clone()),
            services: rupu_runtime::assembly::LaunchServices {
                active_run_cancel: Some(cancellation.token.clone()),
                authorizer: call_authorizer,
                session_orchestration: orchestration.enabled,
                session_reads,
                builtin_session_harness: session.builtin_harness,
                tool_catalog,
                launcher: Some(launcher.clone()),
                workflow_generator: Some(launcher),
                netflow: Some(netflow_sink.clone()),
                provider: Some(prepared),
                skills,
                ..Default::default()
            },
            collectors: Vec::new(),
            link: None,
        };

        // The run's final limits come back on an `Err` too, so a limit
        // learned from an overflow (and the first turn's resolution) is
        // persisted even when the turn then fails (spec 2026-09-30 §6.5) —
        // and so does the conversation as it stood, so a failed turn keeps
        // its prompt and tool work (spec 2026-10-01 §7.3).
        // A turn that cannot be assembled (its grant fails) is a failed
        // turn, recorded like any other, and keeps the session's loaded
        // skills.
        let rupu_agent::RunExit {
            result: outcome,
            final_limits,
            messages: exit_messages,
            loaded_skills,
            unseen_messages,
        } = match refusal {
            Some(refusal) => {
                let (provider, model) = assembler.provider_model_of(&launch);
                let error = rupu_agent::record_unstarted_run(
                    rupu_agent::UnstartedRun {
                        launch_args: &[],
                        transcript_path: &launch.transcript_path,
                        run_id: &launch.run_id,
                        workspace_id: &launch.workspace.id,
                        agent: &launch.agent.name,
                        provider: &provider,
                        model: &model,
                        mode,
                        codename: launch.codename.as_deref(),
                        customer: turn_customer.as_deref(),
                        system_prompt: Some(&launch.agent.system_prompt),
                        prompt: &launch.prompt,
                        launch_skills: &[],
                        launch_preload_skills: &[],
                    },
                    rupu_providers::ProviderError::Preflight(refusal),
                );
                rupu_agent::RunExit {
                    result: Err(error),
                    final_limits: session
                        .model_limits
                        .clone()
                        .unwrap_or_else(rupu_providers::model_limits::ModelLimits::unknown),
                    messages: Vec::new(),
                    loaded_skills: session.loaded_skills.clone(),
                    unseen_messages: session.unseen_messages.clone(),
                }
            }
            None => match assembler.assemble(launch).await {
                Ok(run) => {
                    // Observed assembly evidence, not a speculative configuration
                    // preview. Old snapshots remain explicitly scoped to their turn.
                    let snapshot = serde_json::json!({
                        "schema_version": 1, "session_id": session.session_id,
                        "workspace_id": session.workspace_id,
                        "settings_revision": settings.revision,
                        "orchestration_revision": orchestration.revision,
                        "effective": rupu_runtime::session_readiness::inspect(&run.opts),
                    });
                    if let Err(error) = rupu_runtime::session_orchestration::atomic_json(
                        &session_dir(&global, scope, &session.session_id),
                        "capabilities.json",
                        &snapshot,
                    ) {
                        tracing::warn!(%error, "could not record assembled session capabilities");
                    }
                    if orchestration.enabled {
                        Box::pin(rupu_launch::session::run(
                            run,
                            &orchestration_dir,
                            &session.session_id,
                        ))
                        .await
                    } else {
                        Box::pin(run.run()).await
                    }
                }
                Err(e) => rupu_agent::RunExit {
                    result: Err(e.into_run_error()),
                    final_limits: session
                        .model_limits
                        .clone()
                        .unwrap_or_else(rupu_providers::model_limits::ModelLimits::unknown),
                    messages: Vec::new(),
                    loaded_skills: session.loaded_skills.clone(),
                    unseen_messages: session.unseen_messages.clone(),
                },
            },
        };
        // The turn's cached tokens: the provider-reported total summed over
        // every call (`RunResult.total_tokens_cached`), not the worker's
        // streaming snapshot, which only ever held the last call's figure
        // and stays empty for a provider that sends no usage snapshot.
        let cached_tokens = outcome
            .as_ref()
            .map_or(0, |result| result.total_tokens_cached);
        clear_session_live_usage(&global, scope, &args.session_id)?;

        session = read_session(&global, &args.session_id)?.0;
        session.customer = Some(turn_customer.clone());
        session.updated_at = Utc::now();
        session.active_run_id = None;
        session.active_transcript_path = None;
        session.active_pid = None;
        session.last_run_id = Some(args.run_id.clone());
        session.last_transcript_path = Some(transcript_path.clone());
        session.loaded_skills = loaded_skills;
        session.unseen_messages = unseen_messages;
        // On success AND failure: the limits carry to every later turn
        // without refetching. The note stays with this turn's notice: it
        // describes this resolution, not the limits.
        if !model_overridden {
            session.model_limits = Some(rupu_providers::model_limits::ModelLimits {
                note: None,
                ..final_limits
            });
        }

        let mut run_status = Some(RunStatus::Error);
        let mut duration_ms = 0;
        let mut error_message = None;
        if let Some(run) = session
            .runs
            .iter_mut()
            .find(|run| run.run_id == args.run_id)
        {
            run.completed_at = Some(Utc::now());
            run.transcript_path = transcript_path.clone();
            match &outcome {
                Ok(result) => {
                    run.status = Some(result.status);
                    run_status = Some(result.status);
                    run.total_tokens_in = result.total_tokens_in;
                    run.total_tokens_out = result.total_tokens_out;
                    run.total_tokens_cached = cached_tokens;
                    run.duration_ms = duration_ms_from_transcript(&transcript_path).unwrap_or(0);
                    duration_ms = run.duration_ms;
                    if result.status != RunStatus::Ok {
                        // The run's own words, as `last_error` gets below.
                        run.error = result.error.clone();
                    }
                }
                Err(err) => {
                    let error = failed_turn_error(err);
                    run.status = Some(RunStatus::Error);
                    run.error = Some(error.clone());
                    error_message = Some(error.clone());
                    session.last_error = Some(error);
                }
            }
        }

        match outcome {
            Ok(result) => {
                session.status = if result.status == RunStatus::Ok || result.paused {
                    SessionStatus::Idle
                } else {
                    SessionStatus::Failed
                };
                session.total_turns += result.turns;
                session.total_tokens_in += result.total_tokens_in;
                session.total_tokens_out += result.total_tokens_out;
                session.total_tokens_cached += cached_tokens;
                session.message_history = result.final_messages;
                // This turn's own transcript always reconstructs to exactly
                // `final_messages`: `run_agent` writes a `RunComplete` event
                // at every `Ok(RunResult)` exit (success, max-turns, or a
                // cooperative pause) immediately before returning, so the
                // transcript on disk at `transcript_path` and the message
                // list assigned above are the same snapshot — and every block
                // the runner keeps in its messages is transcribed, including
                // a server-side `fallback` boundary and blocks rupu does not
                // model (`assistant_block`, spec 2026-10-01 §5.4). Safe to
                // record as the seed source regardless of `result.status`.
                session.history_source_transcript = Some(transcript_path.clone());
                session.last_error = if result.status == RunStatus::Ok {
                    None
                } else {
                    // The run's own words (an outcome's title and hint, or
                    // "max turns (N) reached").
                    Some(result.error.clone().unwrap_or_else(|| {
                        format!(
                            "turn ended with status {}",
                            format!("{:?}", result.status).to_lowercase()
                        )
                    }))
                };
            }
            Err(err) => {
                session.status = SessionStatus::Failed;
                session.last_error = Some(failed_turn_error(&err));
                // Token and turn totals are unchanged: nothing measures them
                // here.
                keep_failed_turn_history(&mut session, &transcript_path, exit_messages);
            }
        }

        if let Some(run) = session
            .runs
            .iter_mut()
            .find(|run| run.run_id == args.run_id)
        {
            run.status = run_status;
            run.duration_ms = duration_ms;
            if run.error.is_none() {
                run.error = error_message.or_else(|| session.last_error.clone());
            }
        }

        write_session(&global, scope, &session)?;
        Ok(())
    }
    .await;

    if let Some(cleanup) = mcp_cleanup {
        cleanup.close().await;
    }

    // Flush this turn's ledger — including a `Dropped` line if the
    // writer channel overflowed — whether the block above succeeded or
    // returned early via `?`. See the comment at this function's
    // `body_result` declaration, and `crate::netflow_sink::for_run`'s doc
    // comment: the writer task's periodic ticker is a safety net, not a
    // substitute, for a worker process that may exit shortly after this
    // turn completes.
    netflow.finish().await;
    body_result
}

/// Adopt a failed turn's conversation as it stood when the turn failed — its
/// prompt and any completed tool work (spec 2026-10-01 §7.3).
///
/// The turn's own transcript becomes the next turn's seed source only when it
/// replays to exactly `messages` (a seed source must, or the next turn's
/// replay fails its hash check); otherwise the reference is cleared and the
/// next turn seeds inline. An empty conversation is never adopted: a run that
/// failed before it loaded the session's history (transcript or coverage
/// setup) hands back none, and adopting it would drop the whole session.
fn keep_failed_turn_history(
    session: &mut SessionRecord,
    transcript: &Path,
    messages: Vec<Message>,
) {
    if messages.is_empty() {
        return;
    }
    let replays = rupu_agent::replay::replays_to(transcript, &messages);
    if !replays {
        tracing::warn!(
            transcript = %transcript.display(),
            "the failed turn's transcript does not replay to its conversation; the next turn seeds inline"
        );
    }
    session.message_history = messages;
    session.history_source_transcript = replays.then(|| transcript.to_path_buf());
}

/// A failed turn's `last_error`: the outcome's title ahead of the error
/// (`title — error`) when the failure is a classified outcome, else the
/// error; then the rung-3 hint when the ladder ran out on it.
fn failed_turn_error(err: &rupu_agent::RunError) -> String {
    let error = match err.outcome() {
        Some(outcome) => format!("{} — {err}", outcome.title),
        None => err.to_string(),
    };
    match err.hint() {
        Some(hint) => format!("{error}; {hint}"),
        None => error,
    }
}

fn duration_ms_from_transcript(path: &Path) -> anyhow::Result<u64> {
    let bytes = fs::read(path)?;
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let event: TranscriptEvent = serde_json::from_slice(line)?;
        if let TranscriptEvent::RunComplete { duration_ms, .. } = event {
            return Ok(duration_ms);
        }
    }
    Ok(0)
}

fn ensure_active_scope(scope: SessionScope, command: &str) -> anyhow::Result<()> {
    if scope == SessionScope::Archived {
        anyhow::bail!("{command} does not support archived sessions; restore the session first");
    }
    Ok(())
}

fn ensure_session_not_running(session: &SessionRecord, action: &str) -> anyhow::Result<()> {
    if session
        .active_pid
        .or(session.worker_pid)
        .is_some_and(pid_is_running)
    {
        anyhow::bail!(
            "cannot {action} session {} while the worker is still running",
            session.session_id,
        );
    }
    Ok(())
}

fn reconcile_stale_session(session: &mut SessionRecord) -> bool {
    let worker_alive = session.worker_pid.is_some_and(pid_is_running);
    let active_alive = session.active_pid.is_some_and(pid_is_running);
    if session.status != SessionStatus::Running {
        let mut changed = false;
        if session.worker_pid.is_some() && !worker_alive {
            session.worker_pid = None;
            changed = true;
        }
        if session.active_pid.is_some() && !active_alive {
            session.active_pid = None;
            changed = true;
        }
        if changed {
            session.updated_at = Utc::now();
        }
        return changed;
    }
    if active_alive || worker_alive {
        return false;
    }
    session.status = SessionStatus::Failed;
    session.updated_at = Utc::now();
    session.last_error = Some("session worker exited unexpectedly".into());
    session.last_run_id = session
        .active_run_id
        .clone()
        .or_else(|| session.last_run_id.clone());
    // As in `stop_session_in_place`: `last_transcript_path` (UX only) is
    // promoted to the crashed run's possibly-incomplete transcript, but
    // `message_history` — and therefore `history_source_transcript` — is
    // never touched here, so it stays a valid seed reference.
    session.last_transcript_path = session
        .active_transcript_path
        .clone()
        .or_else(|| session.last_transcript_path.clone());
    session.active_run_id = None;
    session.active_transcript_path = None;
    session.active_pid = None;
    session.worker_pid = None;
    if let Some(run) = session
        .runs
        .last_mut()
        .filter(|run| run.completed_at.is_none())
    {
        run.completed_at = Some(Utc::now());
        run.status.get_or_insert(RunStatus::Error);
        run.error
            .get_or_insert_with(|| "session worker exited unexpectedly".into());
    }
    true
}

/// Appends to `session_id`'s frozen set the operator's invocations this
/// turn gives (`given`, the turn's set), so later turns may load them and
/// read their files; one the set holds already, in the same layer, is
/// skipped, and one that no longer loads is left out, reported by this turn
/// only. Re-reads the record first so a concurrent write is not clobbered.
///
/// The inner error refuses the turn, the record unchanged: the set holds an
/// invoked name from the other layer, which two queued sends can each pass
/// at send time, and a session never binds one name from both layers.
fn persist_operator_skills(
    global: &Path,
    session_id: &str,
    invoked: &[rupu_skills::FrozenSkill],
    given: Option<&rupu_skills::ResolvedSkills>,
) -> anyhow::Result<Result<(), rupu_skills::RunSkillsError>> {
    let gives = |name: &str, layer: rupu_skills::Layer| {
        given
            .and_then(|s| s.get(name))
            .is_some_and(|g| g.skill.layer == layer)
    };
    let (mut current, scope) = read_session(global, session_id)?;
    for f in invoked {
        if let Some(h) = current
            .skill_index
            .iter()
            .find(|h| h.name == f.name && h.layer != f.layer)
        {
            return Ok(Err(rupu_skills::RunSkillsError::HeldInOtherLayer {
                name: f.name.clone(),
                held: h.layer,
                held_installed: gives(&h.name, h.layer),
            }));
        }
    }
    let held = current.skill_index.len();
    for f in invoked {
        if gives(&f.name, f.layer)
            && !current
                .skill_index
                .iter()
                .any(|h| h.name == f.name && h.layer == f.layer)
        {
            current.skill_index.push(f.clone());
        }
    }
    if current.skill_index.len() != held {
        write_session(global, scope, &current)?;
    }
    Ok(Ok(()))
}

/// Why a turn that invoked skills and has no prompt has nothing to send:
/// each invoked skill the turn can't give, and why.
fn nothing_to_send(
    invoked: &[rupu_skills::FrozenSkill],
    missing: &[rupu_skills::MissingSkill],
) -> String {
    let causes: Vec<String> = missing
        .iter()
        .filter(|m| {
            invoked
                .iter()
                .any(|f| f.name == m.name && f.layer == m.layer)
        })
        .map(|m| format!("{} ({}): {}", m.name, m.layer.as_str(), m.reason))
        .collect();
    format!(
        "this turn has no prompt, and none of the skills it invoked can be given: {}",
        causes.join("; ")
    )
}

/// Write `customer` onto `session_id`'s record before a turn or compaction
/// runs: re-read first so a concurrent write is not clobbered (the request's
/// finalize follows the same rule), and write only when it changed.
fn persist_session_customer(
    global: &Path,
    session_id: &str,
    customer: &rupu_transcript::RecordedField,
) -> anyhow::Result<()> {
    let (mut current, scope) = read_session(global, session_id)?;
    if current.customer != *customer {
        current.customer = customer.clone();
        write_session(global, scope, &current)?;
    }
    Ok(())
}

/// The customer `session_id`'s record holds (tri-state,
/// `rupu_transcript::recorded`), active or archived — what a session turn
/// whose transcript predates customers inherits in a listing. `None` when
/// the session can't be found or read (the turn then derives from its
/// workspace like any legacy run).
pub(crate) fn recorded_session_customer(
    global: &Path,
    session_id: &str,
) -> Option<rupu_transcript::RecordedField> {
    #[derive(serde::Deserialize)]
    struct CustomerOnly {
        #[serde(default, deserialize_with = "rupu_transcript::recorded::deserialize")]
        customer: rupu_transcript::RecordedField,
    }
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id.contains("..") {
        return None;
    }
    [SessionScope::Active, SessionScope::Archived]
        .into_iter()
        .find_map(|scope| fs::read(session_record_path(global, scope, session_id)).ok())
        .and_then(|bytes| serde_json::from_slice::<CustomerOnly>(&bytes).ok())
        .map(|c| c.customer)
}

fn session_live_usage_path(global: &Path, scope: SessionScope, session_id: &str) -> PathBuf {
    session_dir(global, scope, session_id).join("live-usage.json")
}

fn session_turn_queue_dir(global: &Path, scope: SessionScope, session_id: &str) -> PathBuf {
    session_dir(global, scope, session_id).join("queue")
}

fn session_turn_request_path(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    request_id: &str,
) -> PathBuf {
    session_turn_queue_dir(global, scope, session_id).join(format!("{request_id}.json"))
}

fn enqueue_session_turn_request(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    request: SessionTurnRequest,
) -> anyhow::Result<()> {
    let dir = session_turn_queue_dir(global, scope, session_id);
    fs::create_dir_all(&dir)?;
    let path = session_turn_request_path(global, scope, session_id, &request.request_id);
    let tmp = path.with_extension("tmp");
    let request = SessionTurnRequest {
        version: if request.project_notes.is_some() {
            6
        } else if request.managed_ownership_recorded || request.managed_owner.is_some() {
            5
        } else if rupu_runtime::session_orchestration::SessionOrchestration::read(&session_dir(
            global, scope, session_id,
        ))?
        .revision
            > 0
        {
            4
        } else if rupu_runtime::session_settings::SessionSettings::read(&session_dir(
            global, scope, session_id,
        ))?
        .revision
            > 0
        {
            3
        } else {
            request.written_version()
        },
        ..request
    };
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(&request)?)?;
    file.sync_all()?;
    fs::rename(&tmp, &path)?;
    #[cfg(unix)]
    fs::File::open(&dir)?.sync_all()?;
    Ok(())
}

fn write_session_live_usage(
    global: &Path,
    scope: SessionScope,
    record: &SessionLiveUsageRecord,
) -> anyhow::Result<()> {
    let dir = session_dir(global, scope, &record.session_id);
    fs::create_dir_all(&dir)?;
    let path = session_live_usage_path(global, scope, &record.session_id);
    let tmp = tempfile::NamedTempFile::new_in(&dir)?;
    fs::write(tmp.path(), serde_json::to_vec_pretty(record)?)?;
    tmp.persist(&path)?;
    Ok(())
}

fn read_session_live_usage(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
) -> anyhow::Result<Option<SessionLiveUsageRecord>> {
    let path = session_live_usage_path(global, scope, session_id);
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&path)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn clear_session_live_usage(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
) -> anyhow::Result<()> {
    let path = session_live_usage_path(global, scope, session_id);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn persist_session_live_usage_snapshot(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
    run_id: &str,
    usage: &SessionLiveUsage,
) -> anyhow::Result<()> {
    if let Some(active_run_id) = read_session(global, session_id)?
        .0
        .active_run_id
        .filter(|active_run_id| active_run_id == run_id)
    {
        let record = SessionLiveUsageRecord {
            version: SessionLiveUsageRecord::VERSION,
            session_id: session_id.to_string(),
            run_id: active_run_id,
            updated_at: Utc::now(),
            usage: usage.clone(),
        };
        write_session_live_usage(global, scope, &record)?;
    }
    Ok(())
}

/// A turn request the worker claimed from the session's queue.
enum ClaimedTurn {
    Request(SessionTurnRequest),
    /// The exact request was cancelled under the same lease used to claim it.
    Cancelled(SessionTurnRequest),
    /// Queued by a newer rupu: it may ask for what this worker can't read,
    /// so the worker fails the turn rather than run it without that.
    Newer {
        managed_owner: Option<rupu_runtime::managed_work::OwnerStamp>,
        version: u32,
        run_id: String,
        prompt: String,
        transcript_path: PathBuf,
    },
}

impl ClaimedTurn {
    fn parse(bytes: &[u8]) -> anyhow::Result<Self> {
        #[derive(Deserialize)]
        struct Header {
            #[serde(default)]
            managed_owner: Option<rupu_runtime::managed_work::OwnerStamp>,
            version: u32,
            run_id: String,
            #[serde(default)]
            prompt: String,
            transcript_path: PathBuf,
        }
        let header: Header = serde_json::from_slice(bytes)?;
        if header.version > SessionTurnRequest::VERSION {
            return Ok(ClaimedTurn::Newer {
                managed_owner: header.managed_owner,
                version: header.version,
                run_id: header.run_id,
                prompt: header.prompt,
                transcript_path: header.transcript_path,
            });
        }
        let request: SessionTurnRequest = serde_json::from_slice(bytes)?;
        anyhow::ensure!(
            request.version >= 5
                || (!request.managed_ownership_recorded && request.managed_owner.is_none()),
            "managed turn provenance requires request version 5"
        );
        anyhow::ensure!(
            request.version >= 6 || request.project_notes.is_none(),
            "Project-note inputs require request version 6"
        );
        if let Some(notes) = &request.project_notes {
            notes.validate()?;
        }
        Ok(ClaimedTurn::Request(request))
    }

    fn execution_context(
        &self,
        global: &Path,
    ) -> anyhow::Result<Option<rupu_runtime::managed_work::Context>> {
        Ok(self
            .managed_owner()
            .map(|owner| rupu_runtime::managed_work::Context::from_stamp(global, owner))
            .transpose()?)
    }

    fn managed_owner(&self) -> Option<&rupu_runtime::managed_work::OwnerStamp> {
        match self {
            Self::Request(request) | Self::Cancelled(request) => request.managed_owner.as_ref(),
            Self::Newer { managed_owner, .. } => managed_owner.as_ref(),
        }
    }

    fn run_id(&self) -> &str {
        match self {
            ClaimedTurn::Request(request) | ClaimedTurn::Cancelled(request) => &request.run_id,
            ClaimedTurn::Newer { run_id, .. } => run_id,
        }
    }

    fn transcript_path(&self) -> &Path {
        match self {
            ClaimedTurn::Request(request) | ClaimedTurn::Cancelled(request) => {
                &request.transcript_path
            }
            ClaimedTurn::Newer {
                transcript_path, ..
            } => transcript_path,
        }
    }
}

fn claim_next_session_turn_request(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
) -> anyhow::Result<Option<(ClaimedTurn, PathBuf)>> {
    // The configured storage root may itself use an alias (for example macOS
    // /var -> /private/var). Resolve that trusted root once, before appending
    // session/queue components that must still pass the no-follow walk.
    let canonical_global = match global.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let global = canonical_global.as_path();
    let dir = session_turn_queue_dir(global, scope, session_id);
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut paths = Vec::new();
    for (index, entry) in fs::read_dir(&dir)?.enumerate() {
        anyhow::ensure!(index < 4096, "session queue exceeds claim inspection limit");
        let path = entry?.path();
        if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("json" | "cancelled")
        ) {
            paths.push(path);
        }
    }
    paths.sort();
    for path in paths {
        let bytes = match read_session_queue_entry(&path) {
            Ok(bytes) => bytes,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        let request = ClaimedTurn::parse(&bytes)
            .with_context(|| format!("parse session turn request {}", path.display()))?;
        let cancelled = path.extension().and_then(|ext| ext.to_str()) == Some("cancelled");
        let mut ownership = if let Some(stamp) = request.managed_owner() {
            anyhow::ensure!(
                matches!(stamp.kind.as_str(), "session_turn" | "session_compaction"),
                "queued ownership has another producer kind"
            );
            if let ClaimedTurn::Request(request) = &request {
                anyhow::ensure!(
                    (stamp.kind == "session_compaction") == request.compact,
                    "queued ownership does not match compaction mode"
                );
            }
            anyhow::ensure!(
                stamp.target == format!("{session_id}/{}", request.run_id()),
                "queued ownership targets another turn"
            );
            let context = rupu_runtime::managed_work::Context::from_stamp(global, stamp)?;
            let guard = match context.lock_owner(stamp) {
                Ok(guard) => guard,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            if !cancelled
                && (guard.ensure_open().is_err()
                    || guard.state() == rupu_runtime::managed_work::IntentState::Terminal)
            {
                // Fenced owned turns stay pending for exact drain cancellation.
                // An unrelated unowned turn may still be observed separately.
                continue;
            }
            Some(guard)
        } else {
            anyhow::ensure!(
                !cancelled,
                "unowned cancellation tombstone is not authoritative"
            );
            None
        };
        // Cancellation could have won after our initial read, before the lease.
        let current = match read_session_queue_entry(&path) {
            Ok(current) => current,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        anyhow::ensure!(bytes == current, "queued turn changed during claim");
        if cancelled {
            // Repair a crash after the cancellation rename but before its
            // journal write. This tombstone can never enter inference.
            ownership
                .as_mut()
                .context("cancelled turn is missing ownership lease")?
                .terminal("cancelled_before_execution")?;
        }
        let claimed = path.with_extension("processing");
        anyhow::ensure!(!claimed.exists(), "turn already has a processing record");
        if fs::rename(&path, &claimed).is_err() {
            continue;
        }
        let request = if cancelled {
            let ClaimedTurn::Request(request) = request else {
                anyhow::bail!("cannot project cancellation of a newer turn version");
            };
            ClaimedTurn::Cancelled(request)
        } else {
            if let Some(owner) = ownership.as_mut() {
                owner.set_running(Some(std::process::id()))?;
            }
            request
        };
        return Ok(Some((request, claimed)));
    }
    Ok(None)
}

fn read_session_queue_entry(path: &Path) -> anyhow::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        rupu_runtime::session_pending_cancel::read_turn_bytes(
            path.parent().context("queue entry has no directory")?,
            path.file_name().context("queue entry has no name")?,
        )
    }
    #[cfg(not(unix))]
    {
        Ok(fs::read(path)?)
    }
}

fn clear_session_turn_queue(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
) -> anyhow::Result<()> {
    let dir = session_turn_queue_dir(global, scope, session_id);
    if dir.is_dir() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("remove session queue {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
fn session_has_pending_turn_requests(
    global: &Path,
    scope: SessionScope,
    session_id: &str,
) -> anyhow::Result<bool> {
    let dir = session_turn_queue_dir(global, scope, session_id);
    if !dir.is_dir() {
        return Ok(false);
    }
    Ok(fs::read_dir(&dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .any(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json")))
}

fn write_session(
    global: &Path,
    scope: SessionScope,
    session: &SessionRecord,
) -> anyhow::Result<()> {
    persist_session(global, scope, session, false)
}

/// Enqueue updates only the turn roster and execution pointers. A provider may
/// have completed since the sender read its snapshot; retain that conversation.
fn write_enqueued_session(
    global: &Path,
    scope: SessionScope,
    session: &SessionRecord,
) -> anyhow::Result<()> {
    persist_session(global, scope, session, true)
}

fn persist_session(
    global: &Path,
    scope: SessionScope,
    session: &SessionRecord,
    enqueuing: bool,
) -> anyhow::Result<()> {
    let dir = session_dir(global, scope, &session.session_id);
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    let _lease = rupu_runtime::session_persistence::SessionPersistenceLease::acquire(&dir)?;
    let path = session_record_path(global, scope, &session.session_id);
    let existing = match fs::read(&path) {
        Ok(bytes) => Some(parse_session_record(&bytes)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let modern = |record: &SessionRecord| {
        record
            .runs
            .iter()
            .any(|run| run.managed_ownership_recorded || run.managed_owner.is_some())
    };
    let mut next = session.clone();
    if let Some(existing) = existing.filter(|existing| modern(existing) || modern(session)) {
        anyhow::ensure!(
            existing.session_id == session.session_id,
            "session identity changed while saving"
        );
        if enqueuing {
            anyhow::ensure!(
                existing.status != SessionStatus::Stopped,
                "session was stopped before turn publication"
            );
            next = existing.clone();
            next.updated_at = next.updated_at.max(session.updated_at);
            next.last_error = None;
            next.worker_pid = session.worker_pid;
            next.worker_binary_mtime = session.worker_binary_mtime;
            if next.status != SessionStatus::Running {
                let queued = session
                    .runs
                    .last()
                    .context("enqueued session has no new turn")?;
                next.status = SessionStatus::Running;
                next.active_run_id = Some(queued.run_id.clone());
                next.active_transcript_path = Some(queued.transcript_path.clone());
                next.active_pid = session.worker_pid;
            }
        }
        next.runs = merge_session_runs(&existing.runs, &session.runs)?;
        next.total_turns = next.total_turns.max(existing.total_turns);
        next.total_tokens_in = next.total_tokens_in.max(existing.total_tokens_in);
        next.total_tokens_out = next.total_tokens_out.max(existing.total_tokens_out);
        next.total_tokens_cached = next.total_tokens_cached.max(existing.total_tokens_cached);
    }
    next.version = next.written_version();
    let durable = modern(&next);
    let tmp = tempfile::NamedTempFile::new_in(&dir)?;
    fs::write(tmp.path(), serde_json::to_vec_pretty(&next)?)?;
    if durable {
        tmp.as_file().sync_all()?;
    }
    tmp.persist(&path)?;
    #[cfg(unix)]
    if durable {
        fs::File::open(&dir)?.sync_all()?;
    }
    Ok(())
}

/// Preserve append-only run identity across stale whole-record snapshots. A
/// terminal run cannot regress to queued, and ownership can never be reassigned.
fn merge_session_runs(
    stored: &[SessionRunRecord],
    proposed: &[SessionRunRecord],
) -> anyhow::Result<Vec<SessionRunRecord>> {
    let mut merged = stored.to_vec();
    let mut positions = std::collections::HashMap::new();
    for (index, run) in stored.iter().enumerate() {
        anyhow::ensure!(
            positions.insert(run.run_id.as_str(), index).is_none(),
            "duplicate stored session run identity"
        );
    }
    let mut seen = std::collections::HashSet::new();
    for run in proposed {
        anyhow::ensure!(
            seen.insert(run.run_id.as_str()),
            "duplicate proposed session run identity"
        );
        if let Some(&index) = positions.get(run.run_id.as_str()) {
            let previous = &stored[index];
            anyhow::ensure!(
                previous.managed_owner == run.managed_owner
                    && previous.managed_ownership_recorded == run.managed_ownership_recorded,
                "session run ownership cannot change during persistence"
            );
            if previous.status.is_none() {
                let mut update = run.clone();
                update.pid = update.pid.or(previous.pid);
                merged[index] = update;
            }
        } else {
            merged.push(run.clone());
        }
    }
    Ok(merged)
}

/// Load a session by identifier.
///
/// Accepts a full id, the compact `head…tail` form printed by tables,
/// a bare suffix, or an unambiguous prefix. Ambiguity is always an
/// error listing every candidate — never a silent pick, and never a
/// preference for `Active` over `Archived`.
fn read_session(global: &Path, fragment: &str) -> anyhow::Result<(SessionRecord, SessionScope)> {
    // Fast path: an exact id, no directory scan.
    for scope in [SessionScope::Active, SessionScope::Archived] {
        let path = session_record_path(global, scope, fragment);
        if path.is_file() {
            let bytes = fs::read(&path)
                .with_context(|| format!("read session record {}", path.display()))?;
            return Ok((parse_session_record(&bytes)?, scope));
        }
    }

    let (id, scope) = resolve_session_fragment(global, fragment)?;
    let path = session_record_path(global, scope, &id);
    let bytes =
        fs::read(&path).with_context(|| format!("read session record {}", path.display()))?;
    Ok((parse_session_record(&bytes)?, scope))
}

/// Session directory names in one scope. Reads directory entries only —
/// no `session.json` parsing — so resolution stays cheap as history
/// grows.
fn session_ids_in_scope(global: &Path, scope: SessionScope) -> anyhow::Result<Vec<String>> {
    let dir = match scope {
        SessionScope::Active => sessions_dir(global),
        SessionScope::Archived => archived_sessions_dir(global),
    };
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.path().join("session.json").is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

fn resolve_session_fragment(
    global: &Path,
    fragment: &str,
) -> anyhow::Result<(String, SessionScope)> {
    use crate::output::ids::{resolve, Resolution};
    use std::collections::HashMap;

    let mut candidates = Vec::new();
    let mut scope_of: HashMap<String, SessionScope> = HashMap::new();
    for scope in [SessionScope::Active, SessionScope::Archived] {
        for id in session_ids_in_scope(global, scope)? {
            scope_of.insert(id.clone(), scope);
            candidates.push(id);
        }
    }

    // Codename (`crew` or `crew/role`) → the most recent session of that crew.
    if fragment.parse::<rupu_codename::Codename>().is_ok() {
        let mut crews = Vec::new();
        for scope in [SessionScope::Active, SessionScope::Archived] {
            for stored in load_sessions_in_scope(global, scope).unwrap_or_default() {
                let rec = stored.record();
                let shown = crate::output::codename::display_codename(
                    rec.codename.as_deref(),
                    &rec.session_id,
                    Some(&rec.agent_name),
                );
                let crew = shown
                    .parse::<rupu_codename::Codename>()
                    .map(|c| c.crew)
                    .unwrap_or_else(|_| shown.split('/').next().unwrap_or("").to_string());
                crews.push(crate::output::codename::CrewCandidate {
                    id: rec.session_id.clone(),
                    crew,
                    started_at: rec.created_at,
                });
            }
        }
        if let Some(id) = crate::output::codename::resolve_codename_fragment(&crews, fragment) {
            if let Some(scope) = scope_of.get(&id).copied() {
                return Ok((id, scope));
            }
        }
    }

    match resolve(&candidates, fragment) {
        Resolution::Unique(id) => {
            let scope = scope_of
                .get(&id)
                .copied()
                .expect("resolved id came from the candidate set");
            Ok((id, scope))
        }
        Resolution::NotFound => anyhow::bail!("unknown session: {fragment}"),
        Resolution::Ambiguous(matches) => {
            let mut msg = format!(
                "ambiguous session id — {} sessions match `{fragment}`",
                matches.len()
            );
            for id in &matches {
                let scope = scope_of.get(id).map(|s| s.as_str()).unwrap_or("unknown");
                msg.push_str(&format!("\n  {id}  {scope}"));
            }
            anyhow::bail!(msg)
        }
    }
}

fn move_session_scope(
    global: &Path,
    session_id: &str,
    from: SessionScope,
    to: SessionScope,
) -> anyhow::Result<()> {
    let src = session_dir(global, from, session_id);
    let dst = session_dir(global, to, session_id);
    if dst.exists() {
        anyhow::bail!("session {} already exists in {}", session_id, to.as_str());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&src, &dst)
        .with_context(|| format!("move session {} → {}", src.display(), dst.display()))?;
    Ok(())
}

fn move_session_owned_transcripts(
    session: &mut SessionRecord,
    target_scope: SessionScope,
) -> anyhow::Result<()> {
    let active_root = session.transcripts_dir.clone();
    let archived_root = paths::archived_transcripts_dir(&active_root);
    fs::create_dir_all(&active_root)?;
    fs::create_dir_all(&archived_root)?;

    for run in &mut session.runs {
        let active_path = active_root.join(format!("{}.jsonl", run.run_id));
        let archived_path = archived_root.join(format!("{}.jsonl", run.run_id));
        let active_meta = metadata_path_for_run(&active_root, &run.run_id);
        let archived_meta = metadata_path_for_run(&archived_root, &run.run_id);
        match target_scope {
            SessionScope::Active => {
                move_if_exists(&run.transcript_path, &active_path)?;
                move_if_exists(&archived_path, &active_path)?;
                move_if_exists(&archived_meta, &active_meta)?;
                run.transcript_path = active_path;
            }
            SessionScope::Archived => {
                move_if_exists(&run.transcript_path, &archived_path)?;
                move_if_exists(&active_path, &archived_path)?;
                move_if_exists(&active_meta, &archived_meta)?;
                run.transcript_path = archived_path;
            }
        }
    }

    if let Some(run_id) = session.last_run_id.as_deref() {
        session.last_transcript_path =
            Some(transcript_path_for_scope(session, run_id, target_scope));
    }
    if let Some(run_id) = session.active_run_id.as_deref() {
        session.active_transcript_path =
            Some(transcript_path_for_scope(session, run_id, target_scope));
    }
    session.updated_at = Utc::now();
    Ok(())
}

fn transcript_path_for_scope(
    session: &SessionRecord,
    run_id: &str,
    scope: SessionScope,
) -> PathBuf {
    match scope {
        SessionScope::Active => session.transcripts_dir.join(format!("{run_id}.jsonl")),
        SessionScope::Archived => paths::archived_transcripts_dir(&session.transcripts_dir)
            .join(format!("{run_id}.jsonl")),
    }
}

fn move_if_exists(from: &Path, to: &Path) -> anyhow::Result<()> {
    if !from.exists() || from == to {
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if to.exists() {
        fs::remove_file(to).with_context(|| format!("remove {}", to.display()))?;
    }
    fs::rename(from, to).with_context(|| format!("move {} → {}", from.display(), to.display()))?;
    Ok(())
}

// Process liveness/termination live in `rupu_orchestrator::runs`: one
// `kill(2)`-backed implementation, no subprocess, and a single place where
// the "never signal ourselves" rule is enforced (the guard below used to
// live here — see `terminate_pid`'s doc comment, and
// `terminate_pid_refuses_to_signal_this_process` for the regression test).
use rupu_orchestrator::runs::{pid_is_running, terminate_pid};
use rupu_runtime::session_worker_lease::SessionWorkerLease;

#[cfg(test)]
#[path = "session_notes_tests.rs"]
mod session_notes_tests;

#[cfg(test)]
#[path = "session_command_tests.rs"]
mod session_command_tests;
#[path = "session_workflow_context.rs"]
mod workflow_context;

#[cfg(test)]
#[path = "session_mcp_tests.rs"]
mod session_mcp_tests;

#[cfg(test)]
#[path = "session_harness_tests.rs"]
mod session_harness_tests;

#[cfg(test)]
#[path = "session_skills_tests.rs"]
mod skills_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn managed_queue_fixture() -> (
        tempfile::TempDir,
        rupu_runtime::managed_work::Context,
        SessionRecord,
        rupu_runtime::managed_work::OwnerStamp,
    ) {
        let root = tempfile::tempdir().unwrap();
        let context = rupu_runtime::managed_work::Context::activate(
            root.path(),
            "352b0b5b-8851-4c1c-9c91-5c347bdc2f18",
        )
        .unwrap();
        let mut session = test_session_record();
        session.runs.clear();
        // This fixture starts with one pending turn and no completed history.
        // Persistence intentionally never lowers recorded cumulative counters.
        session.total_turns = 0;
        session.total_tokens_in = 0;
        session.total_tokens_out = 0;
        session.total_tokens_cached = 0;
        session.transcripts_dir = root.path().join("transcripts");
        session.status = SessionStatus::Idle;
        session.worker_pid = None;
        session.active_pid = None;
        session.active_run_id = None;
        let admission = context
            .begin("session_turn", &format!("{}/run_owned", session.session_id))
            .unwrap();
        let owner = admission.stamp().clone();
        session.runs.push(SessionRunRecord {
            managed_ownership_recorded: true,
            managed_owner: Some(owner.clone()),
            run_id: "run_owned".to_owned(),
            prompt: "do not execute".to_owned(),
            transcript_path: session.transcripts_dir.join("run_owned.jsonl"),
            started_at: Utc::now(),
            completed_at: None,
            status: None,
            total_tokens_in: 0,
            total_tokens_out: 0,
            total_tokens_cached: 0,
            duration_ms: 0,
            pid: None,
            error: None,
        });
        write_session(root.path(), SessionScope::Active, &session).unwrap();
        enqueue_session_turn_request(
            root.path(),
            SessionScope::Active,
            &session.session_id,
            SessionTurnRequest {
                project_notes: None,
                managed_ownership_recorded: true,
                managed_owner: Some(owner.clone()),
                version: 5,
                request_id: "req_owned".to_owned(),
                run_id: "run_owned".to_owned(),
                prompt: "do not execute".to_owned(),
                transcript_path: session.transcripts_dir.join("run_owned.jsonl"),
                enqueued_at: Utc::now(),
                compact: false,
                operator_skills: Vec::new(),
            },
        )
        .unwrap();
        drop(admission);
        (root, context, session, owner)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_cancel_before_session_monitor_is_not_lost() {
        let (root, context, session, owner) = managed_queue_fixture();
        // Reproduces cancellation in the gap after dequeue but before the
        // regular active-turn cancellation file is advertised.
        context.request_cancel(&owner).unwrap();
        let turn = rupu_runtime::managed_work::Context::from_stamp(root.path(), &owner).unwrap();
        rupu_runtime::managed_work::scope(Some(turn), async {
            let cancellation = SessionTurnCancellation::start(
                root.path(),
                SessionScope::Active,
                &session.session_id,
                "run_owned",
            )
            .unwrap();
            assert!(cancellation.token.is_cancelled());
        })
        .await;
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_session_cancel_bridge_observes_durable_request_after_start() {
        let (root, context, session, owner) = managed_queue_fixture();
        let turn = rupu_runtime::managed_work::Context::from_stamp(root.path(), &owner).unwrap();
        rupu_runtime::managed_work::scope(Some(turn), async {
            let cancellation = SessionTurnCancellation::start(
                root.path(),
                SessionScope::Active,
                &session.session_id,
                "run_owned",
            )
            .unwrap();
            assert!(!cancellation.token.is_cancelled());
            context.request_cancel(&owner).unwrap();
            tokio::time::timeout(Duration::from_secs(1), cancellation.token.cancelled())
                .await
                .unwrap();
        })
        .await;
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
        let directory = session_dir(root.path(), SessionScope::Active, &session.session_id);
        assert!(!directory.join("cancel-run_owned.owner.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_session_cancel_bridge_rejects_wrong_turn_before_advertising_control() {
        let (root, _, session, owner) = managed_queue_fixture();
        let turn = rupu_runtime::managed_work::Context::from_stamp(root.path(), &owner).unwrap();
        rupu_runtime::managed_work::scope(Some(turn), async {
            assert!(SessionTurnCancellation::start(
                root.path(),
                SessionScope::Active,
                &session.session_id,
                "run_other"
            )
            .is_err());
        })
        .await;
        let directory = session_dir(root.path(), SessionScope::Active, &session.session_id);
        assert!(!directory.join("cancel-run_other.owner.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queued_compaction_observes_managed_cancel_without_an_active_file_signal() {
        let (root, context, mut session, _) = managed_queue_fixture();
        let guard = context
            .begin(
                "session_compaction",
                &format!("{}/run_compact", session.session_id),
            )
            .unwrap();
        let owner = guard.stamp().clone();
        let turn = guard.context();
        drop(guard);
        let mut record = session.runs[0].clone();
        record.run_id = "run_compact".to_owned();
        record.managed_owner = Some(owner.clone());
        session.runs.push(record);
        write_session(root.path(), SessionScope::Active, &session).unwrap();
        rupu_runtime::managed_work::scope(Some(turn), async {
            let cancellation = SessionTurnCancellation::start(
                root.path(),
                SessionScope::Active,
                &session.session_id,
                "run_compact",
            )
            .unwrap();
            context.request_cancel(&owner).unwrap();
            tokio::time::timeout(Duration::from_secs(1), cancellation.token.cancelled())
                .await
                .unwrap();
        })
        .await;
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unowned_session_cancel_bridge_retains_exact_file_control() {
        let (root, _, mut session, _) = managed_queue_fixture();
        session.active_run_id = Some("run_external".to_owned());
        session.active_pid = Some(std::process::id());
        write_session(root.path(), SessionScope::Active, &session).unwrap();
        let directory = session_dir(root.path(), SessionScope::Active, &session.session_id);
        rupu_runtime::managed_work::scope(None, async {
            let cancellation = SessionTurnCancellation::start(
                root.path(),
                SessionScope::Active,
                &session.session_id,
                "run_external",
            )
            .unwrap();
            rupu_runtime::session_cancel::request(&directory, "run_external", |_, _| true).unwrap();
            tokio::time::timeout(Duration::from_secs(1), cancellation.token.cancelled())
                .await
                .unwrap();
        })
        .await;
    }

    #[cfg(unix)]
    #[test]
    fn managed_turn_versions_preserve_ownership_and_refuse_legacy_workers() {
        let (root, _, session, owner) = managed_queue_fixture();
        let bytes = fs::read(session_turn_request_path(
            root.path(),
            SessionScope::Active,
            &session.session_id,
            "req_owned",
        ))
        .unwrap();
        let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request["version"], 5);
        assert_eq!(request["managed_owner"]["intent_id"], owner.intent_id);
        let (stored, _) = read_session(root.path(), &session.session_id).unwrap();
        assert_eq!(stored.version, 9);
        assert_eq!(stored.runs[0].managed_owner.as_ref(), Some(&owner));
        let mut downgraded = serde_json::to_value(&stored).unwrap();
        downgraded["version"] = serde_json::json!(8);
        assert!(parse_session_record(&serde_json::to_vec(&downgraded).unwrap()).is_err());
        let mut downgraded = request;
        downgraded["version"] = serde_json::json!(4);
        assert!(ClaimedTurn::parse(&serde_json::to_vec(&downgraded).unwrap()).is_err());
    }

    #[cfg(unix)]
    fn append_owned_fixture_turn(
        context: &rupu_runtime::managed_work::Context,
        session: &mut SessionRecord,
        run_id: &str,
    ) {
        let owner = context
            .begin("session_turn", &format!("{}/{run_id}", session.session_id))
            .unwrap();
        let mut run = session.runs[0].clone();
        run.run_id = run_id.to_owned();
        run.managed_owner = Some(owner.stamp().clone());
        run.transcript_path = session.transcripts_dir.join(format!("{run_id}.jsonl"));
        run.status = None;
        run.completed_at = None;
        session.runs.push(run);
    }

    #[cfg(unix)]
    #[test]
    fn stale_worker_save_preserves_a_concurrently_enqueued_owned_turn() {
        let (root, context, mut sender, _) = managed_queue_fixture();
        let mut worker = sender.clone();
        append_owned_fixture_turn(&context, &mut sender, "run_next");
        write_enqueued_session(root.path(), SessionScope::Active, &sender).unwrap();
        worker.runs[0].status = Some(RunStatus::Ok);
        worker.runs[0].completed_at = Some(Utc::now());
        worker.total_turns = 1;
        write_session(root.path(), SessionScope::Active, &worker).unwrap();
        let stored = read_session(root.path(), &sender.session_id).unwrap().0;
        assert_eq!(stored.runs.len(), 2);
        assert_eq!(stored.runs[0].status, Some(RunStatus::Ok));
        assert_eq!(stored.runs[1].run_id, "run_next");
        assert_eq!(stored.runs[1].managed_owner, sender.runs[1].managed_owner);
    }

    #[cfg(unix)]
    #[test]
    fn stale_enqueue_cannot_restore_pending_status_or_erase_completed_history() {
        let (root, context, mut finished, _) = managed_queue_fixture();
        let mut sender = finished.clone();
        finished.runs[0].status = Some(RunStatus::Ok);
        finished.runs[0].completed_at = Some(Utc::now());
        finished.message_history = vec![Message::assistant("completed answer")];
        finished.total_turns = 1;
        write_session(root.path(), SessionScope::Active, &finished).unwrap();
        append_owned_fixture_turn(&context, &mut sender, "run_next");
        write_enqueued_session(root.path(), SessionScope::Active, &sender).unwrap();
        let stored = read_session(root.path(), &sender.session_id).unwrap().0;
        assert_eq!(stored.runs.len(), 2);
        assert_eq!(stored.runs[0].status, Some(RunStatus::Ok));
        assert_eq!(stored.total_turns, 1);
        assert_eq!(
            serde_json::to_value(stored.message_history).unwrap(),
            serde_json::to_value(finished.message_history).unwrap()
        );
        assert_eq!(stored.active_run_id.as_deref(), Some("run_next"));
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_owned_turn_saves_keep_both_roots_and_refuse_reownership() {
        let (root, context, session, _) = managed_queue_fixture();
        let mut left = session.clone();
        let mut right = session.clone();
        append_owned_fixture_turn(&context, &mut left, "run_left");
        append_owned_fixture_turn(&context, &mut right, "run_right");
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles = [left, right]
            .into_iter()
            .map(|record| {
                let path = root.path().to_owned();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    write_enqueued_session(&path, SessionScope::Active, &record).unwrap();
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().unwrap();
        }
        let mut stored = read_session(root.path(), &session.session_id).unwrap().0;
        assert_eq!(stored.runs.len(), 3);
        stored.runs[0].managed_owner = None;
        assert!(write_session(root.path(), SessionScope::Active, &stored).is_err());
        assert!(read_session(root.path(), &session.session_id)
            .unwrap()
            .0
            .runs[0]
            .managed_owner
            .is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fence_after_claim_aborts_before_provider_entry_and_preserves_later_turns() {
        let (root, context, stale, _) = managed_queue_fixture();
        let (claimed, path) =
            claim_next_session_turn_request(root.path(), SessionScope::Active, &stale.session_id)
                .unwrap()
                .unwrap();
        let mut sender = stale.clone();
        append_owned_fixture_turn(&context, &mut sender, "run_next");
        write_enqueued_session(root.path(), SessionScope::Active, &sender).unwrap();
        context.fence().unwrap();
        work_claimed_turn(
            root.path(),
            SessionScope::Active,
            stale.clone(),
            std::process::id(),
            claimed,
            &path,
        )
        .await
        .unwrap();
        let stored = read_session(root.path(), &stale.session_id).unwrap().0;
        assert_eq!(stored.runs.len(), 2);
        assert_eq!(stored.runs[0].status, Some(RunStatus::Aborted));
        assert_eq!(stored.runs[1].run_id, "run_next");
        assert!(!stored.runs[0].transcript_path.exists());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[cfg(unix)]
    #[test]
    fn newer_session_version_does_not_reclassify_legacy_turns() {
        let (root, _, mut session, _) = managed_queue_fixture();
        let legacy = test_session_record().runs.remove(0);
        assert!(!legacy.managed_ownership_recorded);
        session.runs.insert(0, legacy);
        write_session(root.path(), SessionScope::Active, &session).unwrap();
        let stored = read_session(root.path(), &session.session_id).unwrap().0;
        assert_eq!(stored.version, 9);
        let legacy = stored
            .runs
            .iter()
            .find(|run| run.run_id == "run_prev123")
            .unwrap();
        let owned = stored
            .runs
            .iter()
            .find(|run| run.run_id == "run_owned")
            .unwrap();
        assert!(!legacy.managed_ownership_recorded);
        assert!(legacy.managed_owner.is_none());
        assert!(owned.managed_ownership_recorded);
        assert!(owned.managed_owner.is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_finalization_requires_exact_recorded_terminal_evidence() {
        for status in [RunStatus::Ok, RunStatus::Error, RunStatus::Aborted] {
            let (root, context, mut session, owner) = managed_queue_fixture();
            finish_owned_session_turn(root.path(), &session.session_id, "run_owned", &owner)
                .await
                .unwrap();
            assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
            session.runs[0].status = Some(status);
            write_session(root.path(), SessionScope::Active, &session).unwrap();
            finish_owned_session_turn(root.path(), &session.session_id, "run_wrong", &owner)
                .await
                .unwrap();
            assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
            finish_owned_session_turn(root.path(), &session.session_id, "run_owned", &owner)
                .await
                .unwrap();
            assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn managed_claim_is_serialized_with_pending_cancel_and_cannot_cancel_next_turn() {
        use rupu_runtime::session_pending_cancel::{request, PendingCancelResult};
        let (root, _, session, owner) = managed_queue_fixture();
        let claimed =
            claim_next_session_turn_request(root.path(), SessionScope::Active, &session.session_id)
                .unwrap()
                .unwrap();
        assert_eq!(claimed.0.run_id(), "run_owned");
        assert_eq!(
            request(root.path(), &session.session_id, "run_owned", &owner).unwrap(),
            PendingCancelResult::AlreadyClaimed
        );
        assert!(request(root.path(), &session.session_id, "run_other", &owner).is_err());
        assert!(claimed.1.exists());
    }

    #[cfg(unix)]
    #[test]
    fn managed_claim_accepts_configured_root_alias() {
        let (root, _, session, _) = managed_queue_fixture();
        let aliases = tempfile::tempdir().unwrap();
        let alias = aliases.path().join("configured-home");
        std::os::unix::fs::symlink(root.path(), &alias).unwrap();
        let (claimed, processing) =
            claim_next_session_turn_request(&alias, SessionScope::Active, &session.session_id)
                .unwrap()
                .unwrap();
        assert_eq!(claimed.run_id(), "run_owned");
        assert!(processing.starts_with(root.path().canonicalize().unwrap()));
        assert!(processing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn managed_claim_refuses_symlink_below_configured_root() {
        let (root, context, session, _) = managed_queue_fixture();
        let queue = session_turn_queue_dir(root.path(), SessionScope::Active, &session.session_id);
        let outside = root.path().join("relocated-queue");
        fs::rename(&queue, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &queue).unwrap();
        assert!(claim_next_session_turn_request(
            root.path(),
            SessionScope::Active,
            &session.session_id
        )
        .is_err());
        assert!(outside.join("req_owned.json").exists());
        assert!(!outside.join("req_owned.processing").exists());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fenced_pending_turn_projects_abort_without_starting_inference() {
        use rupu_runtime::session_pending_cancel::{request, PendingCancelResult};
        let (root, context, session, owner) = managed_queue_fixture();
        context.fence().unwrap();
        assert!(claim_next_session_turn_request(
            root.path(),
            SessionScope::Active,
            &session.session_id
        )
        .unwrap()
        .is_none());
        assert_eq!(
            request(root.path(), &session.session_id, "run_owned", &owner).unwrap(),
            PendingCancelResult::Cancelled
        );
        let (claimed, path) =
            claim_next_session_turn_request(root.path(), SessionScope::Active, &session.session_id)
                .unwrap()
                .unwrap();
        assert!(matches!(claimed, ClaimedTurn::Cancelled(_)));
        work_claimed_turn(
            root.path(),
            SessionScope::Active,
            session.clone(),
            std::process::id(),
            claimed,
            &path,
        )
        .await
        .unwrap();
        let stored = read_session(root.path(), &session.session_id).unwrap().0;
        assert_eq!(stored.runs[0].status, Some(RunStatus::Aborted));
        assert_eq!(stored.runs[0].total_tokens_in, 0);
        assert!(!stored.runs[0].transcript_path.exists());
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_tombstone_repairs_a_crash_before_journal_finalization() {
        let (root, context, session, _) = managed_queue_fixture();
        let path = session_turn_request_path(
            root.path(),
            SessionScope::Active,
            &session.session_id,
            "req_owned",
        );
        fs::rename(&path, path.with_extension("cancelled")).unwrap();
        context.fence().unwrap();
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 1);
        let (claimed, _) =
            claim_next_session_turn_request(root.path(), SessionScope::Active, &session.session_id)
                .unwrap()
                .unwrap();
        assert!(matches!(claimed, ClaimedTurn::Cancelled(_)));
        assert_eq!(context.snapshot(10).unwrap().total_unresolved, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn warm_worker_does_not_adopt_a_later_unowned_turn() {
        let (root, context, session, _) = managed_queue_fixture();
        let bytes = fs::read(session_turn_request_path(
            root.path(),
            SessionScope::Active,
            &session.session_id,
            "req_owned",
        ))
        .unwrap();
        let ClaimedTurn::Request(mut request) = ClaimedTurn::parse(&bytes).unwrap() else {
            panic!("request");
        };
        let owned = ClaimedTurn::Request(request.clone())
            .execution_context(root.path())
            .unwrap();
        assert!(owned.as_ref().unwrap().parent_intent.is_some());
        request.managed_owner = None;
        request.managed_ownership_recorded = true;
        let unowned = ClaimedTurn::Request(request)
            .execution_context(root.path())
            .unwrap();
        rupu_runtime::managed_work::scope(Some(context), async {
            assert!(rupu_runtime::managed_work::Context::current()
                .unwrap()
                .is_some());
            rupu_runtime::managed_work::scope(unowned, async {
                assert!(rupu_runtime::managed_work::Context::current()
                    .unwrap()
                    .is_none());
            })
            .await;
            rupu_runtime::managed_work::scope(owned, async {
                assert!(rupu_runtime::managed_work::Context::current()
                    .unwrap()
                    .unwrap()
                    .parent_intent
                    .is_some());
            })
            .await;
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_admission_refuses_a_turn_before_starting_a_worker() {
        let (root, context, session, _) = managed_queue_fixture();
        context.fence().unwrap();
        rupu_runtime::managed_work::scope(Some(context), async {
            assert!(enqueue_turn_request(
                root.path(),
                &session.session_id,
                "must not run".to_owned(),
                Vec::new()
            )
            .is_err());
        })
        .await;
        let stored = read_session(root.path(), &session.session_id).unwrap().0;
        assert_eq!(stored.worker_pid, None);
        assert_eq!(stored.runs.len(), 1);
    }

    use clap::Parser;
    use rupu_providers::model_tier::ThinkingLevel;

    #[test]
    fn concurrent_session_writes_publish_complete_records() {
        let tmp = tempfile::TempDir::new().unwrap();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let global = tmp.path();
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut record = test_session_record();
                    record.session_id = "ses_concurrent".into();
                    record.last_error = Some(format!("writer {writer}"));
                    barrier.wait();
                    for _ in 0..30 {
                        write_session(global, SessionScope::Active, &record).unwrap();
                        let (saved, _) = read_session(global, &record.session_id).unwrap();
                        assert!(saved.last_error.unwrap().starts_with("writer "));
                    }
                });
            }
        });
        // The record, beside the persistence lease's lock file, which stays.
        let dir = session_dir(tmp.path(), SessionScope::Active, "ses_concurrent");
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["record.persist.lock", "session.json"],
            "no temporary files remain"
        );
    }

    /// Write a session whose runs point at transcripts carrying `usage`
    /// events, and return `(global_dir, session_id)`.
    fn write_session_with_usage_transcripts(
        tmp: &tempfile::TempDir,
        runs: &[(&str, u32)],
    ) -> String {
        let global = tmp.path();
        let session_id = "ses_timeline";
        let transcripts = global.join("transcripts");
        std::fs::create_dir_all(&transcripts).unwrap();

        let mut run_entries = Vec::new();
        for (run_id, turns) in runs {
            let path = transcripts.join(format!("{run_id}.jsonl"));
            // Every real transcript opens with `RunStart`; the usage fold
            // anchors on it (a `Usage` before any `RunStart` is an orphan).
            let mut lines = vec![serde_json::to_string(&TranscriptEvent::RunStart {
                codename: None,
                run_id: run_id.to_string(),
                workspace_id: "ws_1".into(),
                agent: "scout".into(),
                provider: "anthropic".into(),
                model: "opus".into(),
                started_at: Utc::now(),
                mode: RunMode::Bypass,
                schema: None,
                system_prompt: None,
                customer: None,
                launch_skills: Vec::new(),
                launch_preload_skills: Vec::new(),
                launch_args: Vec::new(),
            })
            .unwrap()];
            for _ in 0..*turns {
                lines.push(
                    serde_json::to_string(&TranscriptEvent::Usage {
                        provider: "anthropic".into(),
                        model: "opus".into(),
                        served_model: None,
                        input_tokens: 10,
                        output_tokens: 20,
                        cached_tokens: 0,
                        cache_write_tokens: 0,
                        cache_write_long_tokens: 0,
                        cache_write_unreported: false,
                        purpose: None,
                    })
                    .unwrap(),
                );
            }
            std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
            run_entries.push(serde_json::json!({
                "run_id": run_id,
                "prompt": "go",
                "transcript_path": path,
                "started_at": Utc::now(),
            }));
        }

        let dir = global.join("sessions").join(session_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": SessionRecord::VERSION,
                "session_id": session_id,
                "agent_name": "scout",
                "provider_name": "anthropic",
                "model": "opus",
                "agent_system_prompt": "",
                "max_turns": 50,
                "permission_mode": "bypass",
                "no_stream": false,
                "workspace_id": "ws_1",
                "workspace_path": global,
                "transcripts_dir": transcripts,
                "created_at": Utc::now(),
                "updated_at": Utc::now(),
                "status": "idle",
                "runs": run_entries,
            }))
            .unwrap(),
        )
        .unwrap();
        session_id.to_string()
    }

    /// The series is per TURN, labeled by the owning run, and its `turn`
    /// counter runs globally across the session's runs in recorded order —
    /// the same contract `rupu-cp`'s local `/api/sessions/:id/usage-timeline`
    /// branch produces, since both fold through
    /// `rupu_orchestrator::usage_summary::transcripts_usage`.
    #[test]
    fn session_usage_timeline_emits_one_point_per_turn_labeled_by_run() {
        let tmp = tempfile::tempdir().unwrap();
        let session_id = write_session_with_usage_transcripts(&tmp, &[("run_a", 2), ("run_b", 2)]);

        let series = build_session_usage_timeline(tmp.path(), &session_id).unwrap();

        assert_eq!(series.len(), 4, "two runs x two turns");
        assert_eq!(series[0].label, "run_a");
        assert_eq!(series[0].turn, 1);
        assert_eq!(series[3].label, "run_b");
        assert_eq!(series[3].turn, 4, "turn counter is global across runs");
        assert_eq!(series[0].tokens_in, 10);
        assert_eq!(series[0].tokens_out, 20);
    }

    /// A session that has recorded no runs yet is an empty series, never an
    /// error — the chart renders empty rather than the page 500ing.
    #[test]
    fn session_usage_timeline_is_empty_for_a_session_with_no_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let session_id = write_session_with_usage_transcripts(&tmp, &[]);

        let series = build_session_usage_timeline(tmp.path(), &session_id).unwrap();

        assert!(series.is_empty());
    }

    fn write_session_transcript(path: &Path, assistant_lines: impl IntoIterator<Item = String>) {
        let mut lines = Vec::new();
        lines.push(
            serde_json::to_string(&TranscriptEvent::RunStart {
                run_id: "run_live123".into(),
                workspace_id: "ws_live123".into(),
                agent: "issue-reader".into(),
                provider: "openai".into(),
                model: "gpt-5".into(),
                started_at: Utc::now(),
                mode: RunMode::Bypass,
                schema: None,
                system_prompt: None,
                codename: None,
                customer: None,
                launch_skills: Vec::new(),
                launch_preload_skills: Vec::new(),
                launch_args: Vec::new(),
            })
            .unwrap(),
        );
        for content in assistant_lines {
            lines.push(
                serde_json::to_string(&TranscriptEvent::AssistantMessage {
                    content,
                    thinking: None,
                })
                .unwrap(),
            );
        }
        std::fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    }

    #[test]
    fn parse_attach_command_handles_known_commands() {
        assert!(matches!(
            parse_attach_command("/help"),
            Some(AttachCommand::Help)
        ));
        assert!(matches!(
            parse_attach_command("/status"),
            Some(AttachCommand::Status)
        ));
        assert!(matches!(
            parse_attach_command("/cancel"),
            Some(AttachCommand::Cancel)
        ));
        assert!(matches!(
            parse_attach_command("/stop"),
            Some(AttachCommand::Stop)
        ));
        assert!(matches!(
            parse_attach_command("/runs"),
            Some(AttachCommand::Runs)
        ));
        assert!(matches!(
            parse_attach_command("/compact"),
            Some(AttachCommand::Compact)
        ));
        assert!(matches!(
            parse_attach_command("/coverage"),
            Some(AttachCommand::Coverage)
        ));
        assert!(parse_attach_command("plain prompt").is_none());
        assert!(parse_attach_command("/unknown").is_none());
        match parse_attach_command("/workflow show-run current --view full") {
            Some(AttachCommand::Routed(cmd)) => {
                assert_eq!(cmd.root, "workflow");
                assert_eq!(cmd.args[0], "show-run");
                assert_eq!(cmd.args[1], "current");
            }
            other => panic!("unexpected routed command: {other:?}"),
        }
    }

    #[test]
    fn session_coverage_summary_reflects_ledger_state() {
        use rupu_coverage::{
            flatten, write_snapshot, Attribution, CatalogMode, ConcernsBlock, ConcernsEntry,
            CoveragePaths, FileTouchEvent, IncludeDirective, Surface,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let mut session = test_session_record();
        session.workspace_path = tmp.path().to_path_buf();
        session.session_id = "ses_cov01".into();

        // No `concerns:` declared → no indicator.
        session.concerns = None;
        assert_eq!(session_coverage_summary(&session), None);

        // Concerns declared but no ledger written yet → still no indicator
        // (the header omits a misleading 0/0 until the first turn lands).
        let block = ConcernsBlock {
            entries: vec![ConcernsEntry::Include(IncludeDirective {
                include: "stride".to_string(),
                overrides: vec![],
                mode: CatalogMode::Auto,
                filter: None,
            })],
        };
        session.concerns = Some(block.clone());
        assert_eq!(session_coverage_summary(&session), None);

        // Snapshot the catalog and record a touched file at the session's
        // derived target. Every stride concern now has an in-scope file with
        // no assertion → all gaps → `0/total` complete. (The numerator and
        // denominator mirror `complete_concerns`/`total_concerns` from the
        // shared audit, so the header agrees with what `/coverage` prints.)
        let target = rupu_coverage::target_id(&session.workspace_path, &session.session_id);
        let paths = CoveragePaths::new(&session.workspace_path, &target);
        paths.ensure_dir().unwrap();
        let cat = flatten(&block).unwrap();
        let total = cat.concerns.len();
        write_snapshot(&cat, &paths.catalog).unwrap();
        let touch = FileTouchEvent::Read {
            path: "src/auth/login.rs".into(),
            line_range: [1, 80],
            tool: "read_file".into(),
            attribution: Attribution {
                run_id: "r".into(),
                model: "m".into(),
                surface: Surface::Workflow,
                codename: None,
                agent: None,
                provider: None,
            },
            at: Utc::now(),
        };
        std::fs::write(&paths.files, serde_json::to_string(&touch).unwrap() + "\n").unwrap();

        let summary = session_coverage_summary(&session).expect("summary once ledger exists");
        assert_eq!(summary, (0, total));
        assert!(total > 0);
    }

    #[test]
    fn session_status_detail_includes_current_run_and_mode() {
        let session = test_session_record();
        let detail = session_status_detail(&session);
        assert!(detail.contains("issue-reader"));
        assert!(detail.contains("running"));
        assert!(detail.contains("turns 3"));
        assert!(detail.contains("mode bypass"));
        assert!(detail.contains("run run_live123"));
    }

    #[test]
    fn session_route_detail_includes_repo_target_and_issue() {
        let session = test_session_record();
        let detail = session_route_detail(&session).expect("route detail");
        assert!(detail.contains("repo github:Section9Labs/rupu"));
        assert!(detail.contains("target github:Section9Labs/rupu/issues/42"));
        assert!(detail.contains("issue github:Section9Labs/rupu/issues/42"));
    }

    #[test]
    fn session_start_parses_view_mode() {
        let cli = crate::Cli::try_parse_from([
            "rupu",
            "session",
            "start",
            "issue-reader",
            "--view",
            "full",
        ])
        .expect("cli parses");
        match cli.command {
            crate::Cmd::Session {
                action: Action::Start(args),
            } => assert_eq!(args.view, Some(LiveViewMode::Full)),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn session_send_parses_view_mode() {
        let cli = crate::Cli::try_parse_from([
            "rupu",
            "session",
            "send",
            "ses_01",
            "next prompt",
            "--view",
            "focused",
        ])
        .expect("cli parses");
        match cli.command {
            crate::Cmd::Session {
                action: Action::Send(args),
            } => assert_eq!(args.view, Some(LiveViewMode::Focused)),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn retained_session_screen_rows_respect_width_and_height() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Focused,
        );
        state.push_line(
            crate::output::palette::Status::Active,
            "assistant output  ·  this is a deliberately long line that should wrap cleanly inside the retained session screen without spilling past the requested width",
        );
        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 48, 14);
        assert!(rows.len() <= 14);
        assert!(rows.iter().all(|row| visible_len(row) <= 48));
    }

    #[test]
    fn retained_session_prompt_line_uses_agent_name() {
        let session = test_session_record();
        let state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        let line = render_session_prompt_line(&session, &state, 120);
        // Agent name and prompt arrow are emitted with separate ANSI
        // color escapes between them, so check each segment on its own.
        assert!(line.contains("issue-reader"));
        assert!(line.contains(" > "));
        assert!(!line.contains("ses_test123>"));
    }

    #[test]
    fn plain_letter_keys_start_prompt_instead_of_triggering_actions() {
        let session = SessionRecord {
            status: SessionStatus::Idle,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );

        let control = handle_session_live_keypress(
            Path::new("/tmp/repo"),
            &session,
            &mut state,
            &prefs,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        )
        .expect("keypress handled");

        assert!(matches!(control, AttachControl::Continue));
        assert!(state.prompt_active);
        assert_eq!(state.input_buffer, "s");
        assert!(state.entries.is_empty());
    }

    #[test]
    fn plain_letter_keys_start_prompt_while_running() {
        let session = SessionRecord {
            status: SessionStatus::Running,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );

        let control = handle_session_live_keypress(
            Path::new("/tmp/repo"),
            &session,
            &mut state,
            &prefs,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        )
        .expect("keypress handled");

        assert!(matches!(control, AttachControl::Continue));
        assert!(state.prompt_active);
        assert_eq!(state.input_buffer, "s");
        assert!(state.entries.is_empty());
    }

    #[test]
    fn routed_command_notice_rows_keep_entry_cache_in_lockstep() {
        // Regression for the panic in `render_cached_entry_rows`
        // ("index out of bounds: the len is N but the index is N")
        // triggered by `/issues` / `/workflow` / `/session` / `/transcript`.
        // The routed-command output loop used to call `state.entries.push`
        // directly, leaving `entry_row_cache` shorter than `entries` and
        // causing the next render to panic.
        let session = SessionRecord {
            status: SessionStatus::Running,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        // Mimic the post-subprocess output loop from
        // `execute_routed_session_command`: many notice lines added in
        // sequence. Before the fix this used bare `entries.push` and
        // the cache fell behind by exactly this count.
        for line in 0..40 {
            state.push_entry(SessionEntry::Notice(SessionViewLine {
                status: crate::output::palette::Status::Complete,
                text: format!("routed line {line}"),
                continuation: true,
            }));
        }
        assert_eq!(state.entries.len(), state.entry_row_cache.len());

        // Render should succeed without panic regardless of viewport size.
        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 96, 24);
        assert_eq!(rows.len(), 24);
        // Cache and entries remain in lockstep after rendering.
        assert_eq!(state.entries.len(), state.entry_row_cache.len());
    }

    #[test]
    fn handle_session_live_input_queues_prompt_while_running() {
        let global = tempfile::tempdir().expect("tmpdir");

        // A live worker that is NOT this process. Using `std::process::id()`
        // here used to make `ensure_session_worker` judge the worker stale
        // and `terminate_pid` it — SIGTERMing the test harness and killing
        // the whole `--lib` target before the rest of the suite could run.
        let mut worker = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn stand-in worker");
        let worker_pid = worker.id();

        let session = SessionRecord {
            status: SessionStatus::Running,
            active_pid: Some(worker_pid),
            worker_pid: Some(worker_pid),
            // Match the current binary so the worker is not judged stale;
            // otherwise the reuse path restarts it.
            worker_binary_mtime: current_binary_mtime(),
            ..test_session_record()
        };
        write_session(global.path(), SessionScope::Active, &session).expect("write session");
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );

        let control = handle_session_live_input(
            global.path(),
            &session,
            &mut state,
            &prefs,
            "summarize the repo".into(),
        )
        .expect("input handled");

        assert!(matches!(control, AttachControl::Continue));
        assert_eq!(state.queued_prompts.len(), 1);
        assert!(session_has_pending_turn_requests(
            global.path(),
            SessionScope::Active,
            &session.session_id
        )
        .expect("queue status"));
        assert!(matches!(
            state.entries.first(),
            Some(SessionEntry::UserPrompt { content, queued: true, .. }) if content == "summarize the repo"
        ));

        let _ = worker.kill();
        let _ = worker.wait();
    }

    /// Regression guard for the harness-killing bug above: signalling our own
    /// pid is never correct, and honoring it made `rupu` SIGTERM itself.
    #[test]
    fn terminate_pid_refuses_to_signal_this_process() {
        // If this returns true, the process is already dead and the rest of
        // the suite never runs — which is precisely the failure it guards.
        assert!(
            !terminate_pid(std::process::id()),
            "terminate_pid must refuse its own pid"
        );
    }

    #[test]
    fn claim_next_session_turn_request_returns_oldest_request_first() {
        let global = tempfile::tempdir().expect("tmpdir");
        let session = test_session_record();
        write_session(global.path(), SessionScope::Active, &session).expect("write session");
        enqueue_session_turn_request(
            global.path(),
            SessionScope::Active,
            &session.session_id,
            SessionTurnRequest {
                project_notes: None,
                managed_ownership_recorded: false,
                managed_owner: None,
                version: SessionTurnRequest::VERSION,
                request_id: "01KTEST0000000000000000001".into(),
                run_id: "run_oldest".into(),
                prompt: "first".into(),
                transcript_path: session.transcripts_dir.join("run_oldest.jsonl"),
                enqueued_at: Utc::now(),
                compact: false,
                operator_skills: Vec::new(),
            },
        )
        .expect("enqueue oldest");
        enqueue_session_turn_request(
            global.path(),
            SessionScope::Active,
            &session.session_id,
            SessionTurnRequest {
                project_notes: None,
                managed_ownership_recorded: false,
                managed_owner: None,
                version: SessionTurnRequest::VERSION,
                request_id: "01KTEST0000000000000000002".into(),
                run_id: "run_newest".into(),
                prompt: "second".into(),
                transcript_path: session.transcripts_dir.join("run_newest.jsonl"),
                enqueued_at: Utc::now(),
                compact: false,
                operator_skills: Vec::new(),
            },
        )
        .expect("enqueue newest");

        let (request, claimed_path) = claim_next_session_turn_request(
            global.path(),
            SessionScope::Active,
            &session.session_id,
        )
        .expect("claim request")
        .expect("request present");

        let ClaimedTurn::Request(request) = request else {
            panic!("a request this rupu runs");
        };
        assert_eq!(request.run_id, "run_oldest");
        assert_eq!(request.prompt, "first");
        assert!(claimed_path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "processing"));
    }

    #[test]
    fn reconcile_stale_session_clears_dead_idle_worker() {
        let mut session = SessionRecord {
            status: SessionStatus::Idle,
            worker_pid: Some(u32::MAX),
            active_pid: None,
            ..test_session_record()
        };

        assert!(reconcile_stale_session(&mut session));
        assert_eq!(session.status, SessionStatus::Idle);
        assert_eq!(session.worker_pid, None);
        assert_eq!(session.active_pid, None);
    }

    #[test]
    fn worker_is_stale_detects_a_newer_binary() {
        // binary newer than the worker's stamp -> stale (restart)
        assert!(worker_is_stale(Some(200), Some(100)));
        // same age or older -> not stale (keep)
        assert!(!worker_is_stale(Some(100), Some(100)));
        assert!(!worker_is_stale(Some(100), Some(200)));
        // worker has no stamp (spawned before stamping existed) -> stale
        assert!(worker_is_stale(Some(100), None));
        // can't read the current binary's mtime -> keep (don't churn)
        assert!(!worker_is_stale(None, Some(100)));
        assert!(!worker_is_stale(None, None));
    }

    /// A stand-in worker: a live process that is not this one.
    fn stand_in_worker() -> std::process::Child {
        Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn stand-in worker")
    }

    /// A session between turns whose worker is `worker_pid`, spawned by a
    /// binary older than any on disk (so it is stale).
    fn idle_session_with_worker(worker_pid: u32) -> SessionRecord {
        SessionRecord {
            status: SessionStatus::Idle,
            active_run_id: None,
            active_transcript_path: None,
            active_pid: None,
            worker_pid: Some(worker_pid),
            worker_binary_mtime: Some(0),
            ..test_session_record()
        }
    }

    fn queue_request(global: &Path, session: &SessionRecord, request_id: &str) {
        enqueue_session_turn_request(
            global,
            SessionScope::Active,
            &session.session_id,
            SessionTurnRequest {
                project_notes: None,
                managed_ownership_recorded: false,
                managed_owner: None,
                version: SessionTurnRequest::VERSION,
                request_id: request_id.into(),
                run_id: format!("run_{request_id}"),
                prompt: "next".into(),
                transcript_path: session.transcripts_dir.join("run_next.jsonl"),
                enqueued_at: Utc::now(),
                compact: false,
                operator_skills: Vec::new(),
            },
        )
        .expect("enqueue request");
    }

    #[test]
    fn a_busy_stale_worker_is_reused_not_signalled() {
        let global = tempfile::tempdir().expect("tmpdir");
        let mut worker = stand_in_worker();
        let pid = worker.id();
        let mut session = SessionRecord {
            status: SessionStatus::Running,
            active_run_id: Some("run_live123".into()),
            active_pid: Some(pid),
            ..idle_session_with_worker(pid)
        };
        write_session(global.path(), SessionScope::Active, &session).expect("write session");

        let chosen = ensure_session_worker(global.path(), &mut session, SessionScope::Active)
            .expect("ensure worker");

        assert_eq!(chosen, pid, "the busy worker keeps the session");
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            worker.try_wait().expect("poll worker").is_none(),
            "a busy worker is never signalled"
        );
        let _ = worker.kill();
        let _ = worker.wait();
    }

    #[test]
    fn a_stale_worker_with_a_claimed_turn_is_not_replaced() {
        let global = tempfile::tempdir().expect("tmpdir");
        let mut worker = stand_in_worker();
        let pid = worker.id();
        let mut session = idle_session_with_worker(pid);
        write_session(global.path(), SessionScope::Active, &session).expect("write session");
        let queue =
            session_turn_queue_dir(global.path(), SessionScope::Active, &session.session_id);
        fs::create_dir_all(&queue).unwrap();
        fs::write(queue.join("01KTEST.processing"), b"{}").unwrap();

        assert_eq!(
            choose_worker(global.path(), SessionScope::Active, &session, Some(100)).unwrap(),
            WorkerChoice::Reuse(pid)
        );
        let chosen = ensure_session_worker(global.path(), &mut session, SessionScope::Active)
            .expect("ensure worker");
        assert_eq!(chosen, pid);
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(worker.try_wait().expect("poll worker").is_none());
        let _ = worker.kill();
        let _ = worker.wait();
    }

    #[test]
    fn a_stale_worker_between_turns_is_replaced() {
        let global = tempfile::tempdir().expect("tmpdir");
        let mut worker = stand_in_worker();
        let pid = worker.id();
        let session = idle_session_with_worker(pid);
        assert_eq!(
            choose_worker(global.path(), SessionScope::Active, &session, Some(100)).unwrap(),
            WorkerChoice::Replace(pid)
        );
        // A current worker is reused; a dead one is replaced by a new spawn.
        let current = SessionRecord {
            worker_binary_mtime: Some(100),
            ..session.clone()
        };
        assert_eq!(
            choose_worker(global.path(), SessionScope::Active, &current, Some(100)).unwrap(),
            WorkerChoice::Reuse(pid)
        );
        let _ = worker.kill();
        let _ = worker.wait();
        let dead = SessionRecord {
            worker_pid: Some(u32::MAX),
            ..session
        };
        assert_eq!(
            choose_worker(global.path(), SessionScope::Active, &dead, Some(100)).unwrap(),
            WorkerChoice::Spawn
        );
    }

    #[test]
    fn a_worker_retires_only_between_turns() {
        let minute = std::time::Duration::from_secs(60);
        let idle = SessionRecord {
            active_run_id: None,
            status: SessionStatus::Idle,
            ..test_session_record()
        };
        // A replaced binary retires an idle worker at once.
        assert_eq!(
            retire_reason(&idle, || true, std::time::Duration::ZERO, None),
            Some(RetireReason::NewerBinary)
        );
        // Idle past the timeout: hibernates; short of it, or with no timeout: stays.
        assert_eq!(
            retire_reason(&idle, || false, minute * 31, Some(minute * 30)),
            Some(RetireReason::IdleTimeout)
        );
        assert_eq!(
            retire_reason(&idle, || false, minute * 29, Some(minute * 30)),
            None
        );
        assert_eq!(retire_reason(&idle, || false, minute * 600, None), None);
        // An ask session never hibernates, though a newer binary still retires it.
        let ask = SessionRecord {
            permission_mode: "ask".into(),
            ..idle.clone()
        };
        assert_eq!(
            retire_reason(&ask, || false, minute * 31, Some(minute * 30)),
            None
        );
        assert_eq!(
            retire_reason(&ask, || true, minute, Some(minute * 30)),
            Some(RetireReason::NewerBinary)
        );
        // A running or active turn keeps it, whatever the binary says.
        let running = SessionRecord {
            status: SessionStatus::Running,
            ..idle.clone()
        };
        assert_eq!(
            retire_reason(&running, || true, minute * 31, Some(minute)),
            None
        );
        let active = SessionRecord {
            active_run_id: Some("run_x".into()),
            ..idle
        };
        assert_eq!(
            retire_reason(&active, || true, minute * 31, Some(minute)),
            None
        );
    }

    #[test]
    fn retiring_releases_the_worker_and_touches_nothing_else() {
        let global = tempfile::tempdir().expect("tmpdir");
        let me = std::process::id();
        let session = SessionRecord {
            active_pid: Some(me),
            ..idle_session_with_worker(me)
        };
        write_session(global.path(), SessionScope::Active, &session).expect("write session");

        let outcome = retire_worker(
            global.path(),
            SessionScope::Active,
            &session.session_id,
            me,
            || {},
        )
        .expect("retire");
        assert!(matches!(outcome, RetireOutcome::Retired(_)));
        // Held until the worker exits: a sender waits for it.
        let dir = session_dir(global.path(), SessionScope::Active, &session.session_id);
        assert!(SessionWorkerLease::try_acquire(&dir).unwrap().is_none());
        drop(outcome);

        let (after, _) = read_session(global.path(), &session.session_id).unwrap();
        assert_eq!(after.worker_pid, None);
        assert_eq!(after.active_pid, None);
        assert_eq!(after.status, SessionStatus::Idle, "status is untouched");
    }

    #[test]
    fn a_request_landing_as_the_worker_lets_go_makes_it_stay() {
        let global = tempfile::tempdir().expect("tmpdir");
        let me = std::process::id();
        let session = idle_session_with_worker(me);
        write_session(global.path(), SessionScope::Active, &session).expect("write session");

        let outcome = retire_worker(
            global.path(),
            SessionScope::Active,
            &session.session_id,
            me,
            || queue_request(global.path(), &session, "01KRACE"),
        )
        .expect("retire");
        assert!(matches!(outcome, RetireOutcome::Retaken));
        let (after, _) = read_session(global.path(), &session.session_id).unwrap();
        assert_eq!(
            after.worker_pid,
            Some(me),
            "the worker took the session back"
        );
        assert!(session_has_pending_turn_requests(
            global.path(),
            SessionScope::Active,
            &session.session_id
        )
        .unwrap());
    }

    #[test]
    fn a_worker_defers_retiring_while_a_sender_holds_the_lease_or_turns_are_queued() {
        let global = tempfile::tempdir().expect("tmpdir");
        let me = std::process::id();
        let session = idle_session_with_worker(me);
        write_session(global.path(), SessionScope::Active, &session).expect("write session");
        let dir = session_dir(global.path(), SessionScope::Active, &session.session_id);

        let sender = SessionWorkerLease::acquire(&dir).unwrap();
        let outcome = retire_worker(
            global.path(),
            SessionScope::Active,
            &session.session_id,
            me,
            || {},
        )
        .unwrap();
        assert!(matches!(outcome, RetireOutcome::Deferred));
        drop(sender);

        queue_request(global.path(), &session, "01KQUEUED");
        let outcome = retire_worker(
            global.path(),
            SessionScope::Active,
            &session.session_id,
            me,
            || {},
        )
        .unwrap();
        assert!(matches!(outcome, RetireOutcome::Deferred));
        let (after, _) = read_session(global.path(), &session.session_id).unwrap();
        assert_eq!(after.worker_pid, Some(me));
    }

    #[test]
    fn a_quiet_idle_worker_does_not_reparse_its_record_or_rescan_its_queue() {
        let global = tempfile::tempdir().expect("tmpdir");
        let me = std::process::id();
        let session = idle_session_with_worker(me);
        write_session(global.path(), SessionScope::Active, &session).expect("write session");
        let mut watch = WorkerWatch::new(
            global.path(),
            &session.session_id,
            std::time::Duration::ZERO,
        );

        for _ in 0..5 {
            assert!(watch.refresh(global.path(), &session.session_id).unwrap());
        }
        assert_eq!(watch.parses, 1, "an unchanged record is parsed once");

        let stamp = watch.queue_needs_scan().expect("the first poll scans");
        watch.queue_scanned(stamp).unwrap();
        assert!(!watch.queue_pending());
        assert!(
            watch.queue_needs_scan().is_none(),
            "a quiet queue is not rescanned"
        );

        // A write to the record is read on the next poll.
        let renamed = SessionRecord {
            description: Some("renamed".into()),
            ..session.clone()
        };
        write_session(global.path(), SessionScope::Active, &renamed).unwrap();
        assert!(watch.refresh(global.path(), &session.session_id).unwrap());
        assert_eq!(watch.parses, 2);
        assert_eq!(watch.current().0.description.as_deref(), Some("renamed"));

        // A queued request moves the queue's stamp: the next poll scans.
        queue_request(global.path(), &session, "01KWAKE");
        let stamp = watch.queue_needs_scan().expect("a new request is seen");
        watch.queue_scanned(stamp).unwrap();
        assert!(watch.queue_pending());
        assert!(
            watch.queue_needs_scan().is_some(),
            "a queue holding a request is scanned every poll"
        );
    }

    #[test]
    fn worker_polls_back_off_once_idle() {
        assert_eq!(
            worker_poll_interval(std::time::Duration::ZERO),
            WORKER_POLL_BUSY
        );
        assert_eq!(
            worker_poll_interval(WORKER_IDLE_AFTER),
            WORKER_POLL_IDLE,
            "after ~2s idle a worker polls once a second"
        );
    }

    #[test]
    fn hibernate_releases_an_idle_worker_and_refuses_a_busy_session() {
        let global = tempfile::tempdir().expect("tmpdir");
        let mut worker = stand_in_worker();
        let pid = worker.id();
        let session = SessionRecord {
            worker_binary_mtime: current_binary_mtime(),
            ..idle_session_with_worker(pid)
        };
        let id = session.session_id.clone();

        // Busy: a running turn, a queued one, a claimed one; ask mode.
        for (busy, why) in [
            (
                SessionRecord {
                    status: SessionStatus::Running,
                    active_run_id: Some("run_live".into()),
                    ..session.clone()
                },
                "a turn is running",
            ),
            (
                SessionRecord {
                    permission_mode: "ask".into(),
                    ..session.clone()
                },
                "ask mode",
            ),
        ] {
            write_session(global.path(), SessionScope::Active, &busy).unwrap();
            let err = hibernate_session_in_place(global.path(), &id).unwrap_err();
            assert!(
                err.to_string().contains("cannot hibernate session"),
                "{err}"
            );
            assert!(err.to_string().contains(why), "{err}");
        }
        write_session(global.path(), SessionScope::Active, &session).unwrap();
        let queue = session_turn_queue_dir(global.path(), SessionScope::Active, &id);
        fs::create_dir_all(&queue).unwrap();
        fs::write(queue.join("01KCLAIM.processing"), b"{}").unwrap();
        let err = hibernate_session_in_place(global.path(), &id).unwrap_err();
        assert!(err.to_string().contains("claimed turn"), "{err}");
        fs::remove_file(queue.join("01KCLAIM.processing")).unwrap();
        queue_request(global.path(), &session, "01KQUEUED");
        let err = hibernate_session_in_place(global.path(), &id).unwrap_err();
        assert!(err.to_string().contains("turns are queued"), "{err}");
        assert!(
            worker.try_wait().unwrap().is_none(),
            "a refusal signals nothing"
        );
        clear_session_turn_queue(global.path(), SessionScope::Active, &id).unwrap();

        // Idle: released and signalled; status and membership untouched.
        assert_eq!(
            hibernate_session_in_place(global.path(), &id).unwrap(),
            Hibernated::Released(pid)
        );
        let status = worker.wait().expect("worker exits");
        assert!(!status.success(), "the worker was terminated");
        let (after, _) = read_session(global.path(), &id).unwrap();
        assert_eq!(after.worker_pid, None);
        assert_eq!(after.status, SessionStatus::Idle);
        assert_eq!(
            hibernate_session_in_place(global.path(), &id).unwrap(),
            Hibernated::NoWorker
        );
    }

    #[test]
    fn reactivate_stopped_resumes_to_idle_and_clears_operator_error() {
        let mut session = SessionRecord {
            status: SessionStatus::Stopped,
            last_error: Some("stopped by operator".into()),
            ..test_session_record()
        };
        assert!(reactivate_stopped(&mut session));
        assert_eq!(session.status, SessionStatus::Idle);
        assert_eq!(session.last_error, None);
        // Idempotent: a session that is no longer stopped is left untouched.
        assert!(!reactivate_stopped(&mut session));
        assert_eq!(session.status, SessionStatus::Idle);
    }

    #[test]
    fn reactivate_stopped_preserves_a_non_operator_error() {
        let mut session = SessionRecord {
            status: SessionStatus::Stopped,
            last_error: Some("provider: boom".into()),
            ..test_session_record()
        };
        assert!(reactivate_stopped(&mut session));
        assert_eq!(session.status, SessionStatus::Idle);
        // Only the operator-stop marker is cleared; real errors are kept.
        assert_eq!(session.last_error.as_deref(), Some("provider: boom"));
    }

    #[test]
    fn retained_session_viewport_can_reach_oldest_rows() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Focused,
        );
        for index in 0..700 {
            state.push_line(
                crate::output::palette::Status::Active,
                format!("history line {index:03}"),
            );
        }
        state.viewport.jump_top();
        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 72, 16);
        assert!(rows.iter().any(|row| row.contains("history line 000")));
        assert!(!rows.iter().any(|row| row.contains("history line 699")));
    }

    #[test]
    fn retained_session_attach_bootstraps_from_recent_tail_then_backfills_on_jump_top() {
        let dir = tempfile::tempdir().unwrap();
        let transcript_path = dir.path().join("run_live123.jsonl");
        write_session_transcript(
            &transcript_path,
            (0..220).map(|index| format!("assistant line {index:03}")),
        );

        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = SessionInteractiveState::new(
            transcript_path,
            Some("run_live123".into()),
            LiveViewMode::Focused,
        );

        assert!(state.entries.len() < 221);

        let tail_rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 84, 16);
        assert!(tail_rows
            .iter()
            .any(|row| row.contains("assistant line 219")));
        assert!(!tail_rows
            .iter()
            .any(|row| row.contains("assistant line 000")));

        state.load_all_older_history();
        state.viewport.jump_top();
        let top_rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 84, 16);
        assert!(top_rows
            .iter()
            .any(|row| row.contains("assistant line 000")));
    }

    #[test]
    fn retained_session_viewport_keeps_oldest_rows_visible_when_history_grows() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Focused,
        );
        for index in 0..120 {
            state.push_line(
                crate::output::palette::Status::Active,
                format!("history line {index:03}"),
            );
        }
        state.viewport.jump_top();

        let initial_rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 72, 16);
        assert!(initial_rows
            .iter()
            .any(|row| row.contains("history line 000")));
        assert!(!initial_rows
            .iter()
            .any(|row| row.contains("history line 119")));

        for index in 120..240 {
            state.push_line(
                crate::output::palette::Status::Active,
                format!("history line {index:03}"),
            );
        }

        let grown_rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 72, 16);
        assert!(grown_rows
            .iter()
            .any(|row| row.contains("history line 000")));
        assert!(!grown_rows
            .iter()
            .any(|row| row.contains("history line 239")));
    }

    #[test]
    fn retained_session_rows_group_assistant_text_and_hide_success_tool_output_in_compact() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_user_prompt("summarize the issue", None, false);
        state.push_transcript_event(&TranscriptEvent::AssistantDelta {
            content: "Reading the repo".into(),
        });
        state.push_transcript_event(&TranscriptEvent::ToolCall {
            call_id: "call_123".into(),
            tool: "bash".into(),
            input: serde_json::json!({ "command": "rg session crates/" }),
        });
        state.push_transcript_event(&TranscriptEvent::ToolResult {
            call_id: "call_123".into(),
            output: "line1\nline2\nline3\n".into(),
            error: None,
            duration_ms: 8,
            structured: None,
        });

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 96, 20);
        assert!(rows.iter().any(|row| row.contains("you")));
        assert!(rows.iter().any(|row| row.contains("agent")));
        assert!(rows.iter().any(|row| row.contains("Reading the repo")));
        assert!(rows.iter().any(|row| row.contains("tool bash")));
        assert!(rows.iter().any(|row| row.contains("command: |")));
        assert!(rows.iter().any(|row| row.contains("tool result")));
        assert!(!rows.iter().any(|row| row.contains("line1")));
    }

    #[test]
    fn retained_session_rows_wrap_multiline_assistant_output_with_indentation() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_transcript_event(&TranscriptEvent::AssistantMessage {
            content: "line one with a tab\tvalue\n\nline three after a blank line".into(),
            thinking: None,
        });

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 36, 18);
        assert!(rows.iter().any(|row| row.contains("agent")));
        assert!(rows.iter().any(|row| row.contains("line one with")));
        assert!(rows.iter().any(|row| row.contains("tab    value")));
        assert!(rows.iter().any(|row| row.trim().is_empty() || row == "  "));
        assert!(rows.iter().all(|row| visible_len(row) <= 36));
    }

    #[test]
    fn retained_session_rows_show_thinking_indicator_while_running() {
        let session = SessionRecord {
            status: SessionStatus::Running,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_transcript_event(&TranscriptEvent::TurnStart { turn_idx: 0 });

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 96, 16);
        assert!(rows.iter().any(|row| row.contains("agent")));
        assert!(rows.iter().any(|row| row.contains("thinking")));
    }

    #[test]
    fn retained_session_rows_show_tool_grant_and_skill_events() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_transcript_event(&TranscriptEvent::ToolGrant {
            entries: vec![rupu_transcript::ToolGrantEntry {
                remote: None,
                tool: "read_file".into(),
                reasons: vec!["declared".into()],
            }],
            narrowed: vec![],
            unavailable: vec![],
            skipped: vec![],
        });
        state.push_transcript_event(&TranscriptEvent::SkillIndex {
            skills: vec![rupu_transcript::SkillIndexEntry {
                name: "pdf".into(),
                layer: "global".into(),
                stamp: "ab".repeat(32),
                preload: true,
                indexed: false,
                reason: "agent".into(),
                shipped: false,
            }],
        });
        state.push_transcript_event(&TranscriptEvent::SkillLoad {
            name: "pdf".into(),
            layer: "global".into(),
            content_hash: "cd".repeat(32),
            base_dir: "/h/skills/pdf".into(),
            via: "preload".into(),
        });

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 120, 20);
        assert!(rows.iter().any(|row| row.contains("1 tool: read_file")));
        assert!(rows
            .iter()
            .any(|row| row.contains("1 skill: pdf (preloaded)")));
        assert!(rows
            .iter()
            .any(|row| row.contains("loaded skill pdf (cdcdcdcdcdcd) via preload")));
    }

    #[test]
    fn retained_session_header_shows_model_effort_totals_and_cost() {
        let session = SessionRecord {
            status: SessionStatus::Running,
            provider_name: "openai".into(),
            model: "gpt-5".into(),
            effort: Some(ThinkingLevel::High),
            thinking_display: None,
            ..test_session_record()
        };
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.pricing = PricingConfig::default();
        state.activity = SessionActivity::Thinking;

        // Strip ANSI before asserting. Each token glyph is colored while its
        // value is not, so `⇡` and `120` are not contiguous in the raw string
        // — and the raw form varies with ambient color state, which another
        // test running in parallel can flip.
        let header = strip_ansi(&render_session_header_line(&session, &state, 160));

        // Header shows the workspace label (repo_ref stripped of platform prefix),
        // not the agent name — the agent appears on the prompt row instead.
        assert!(header.contains("Section9Labs/rupu"), "header: {header}");
        assert!(!header.contains("issue-reader"), "header: {header}");
        assert!(header.contains("gpt-5"), "header: {header}");
        // `effort high` became the `⚡<level>` glyph in #303, when the context
        // gauge was added and header width got tight. The same PR dropped the
        // `total <sum>` part and changed `~$` to a plain `$` — this test kept
        // asserting the pre-#303 shape and has been failing ever since.
        assert!(header.contains("⚡high"), "header: {header}");
        assert!(header.contains("⇡120"), "header: {header}");
        assert!(header.contains("⇣45"), "header: {header}");
        assert!(header.contains("⟳18"), "header: {header}");
        assert!(header.contains('$'), "header: {header}");
    }

    #[test]
    fn session_cost_prices_cached_input_at_the_cache_read_rate() {
        // 1M input, half of it cache reads: 0.5M × $10 + 0.5M × $1 = $5.50.
        // Billing the cached half at the full input rate would show $10.00.
        let session = SessionRecord {
            provider_name: "anthropic".into(),
            model: "claude-test-model".into(),
            total_tokens_in: 1_000_000,
            total_tokens_out: 0,
            total_tokens_cached: 500_000,
            ..test_session_record()
        };
        let mut state = fresh_completion_state();
        state.pricing = PricingConfig::default();
        state
            .pricing
            .models
            .entry("anthropic".into())
            .or_default()
            .insert(
                "claude-test-model".into(),
                rupu_config::ModelPricing {
                    input_per_mtok: 10.0,
                    output_per_mtok: 20.0,
                    cached_input_per_mtok: Some(1.0),
                    cache_write_per_mtok: None,
                    cache_write_long_per_mtok: None,
                    long_context: None,
                },
            );
        assert_eq!(
            session_total_cost_detail(&session, &state).as_deref(),
            Some("$5.50")
        );
    }

    #[test]
    fn session_cost_prices_each_turn_transcript_per_call_tier() {
        // Two turns on a tiered model, one call each: 300k and 100k input.
        // Priced from the transcripts, the 300k call bills at the long tier;
        // the session's own totals (400k) could not say which call crossed.
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, input: u32| {
            let p = tmp.path().join(name);
            let mut w = rupu_transcript::JsonlWriter::create(&p).unwrap();
            w.write(&TranscriptEvent::RunStart {
                run_id: name.into(),
                workspace_id: "ws".into(),
                agent: "a".into(),
                provider: "openai-codex".into(),
                model: "gpt-6-astra".into(),
                started_at: chrono::Utc::now(),
                mode: rupu_transcript::RunMode::Bypass,
                schema: None,
                system_prompt: None,
                codename: None,
                customer: None,
                launch_skills: Vec::new(),
                launch_preload_skills: Vec::new(),
                launch_args: Vec::new(),
            })
            .unwrap();
            w.write(&TranscriptEvent::Usage {
                provider: "openai-codex".into(),
                model: "gpt-6-astra".into(),
                served_model: None,
                input_tokens: input,
                output_tokens: 3_500,
                cached_tokens: 0,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                purpose: None,
            })
            .unwrap();
            p
        };
        let a = write("run_a.jsonl", 300_000);
        let b = write("run_b.jsonl", 100_000);
        let turn = |id: &str, path: PathBuf, input: u64| SessionRunRecord {
            managed_ownership_recorded: false,
            managed_owner: None,
            run_id: id.into(),
            prompt: String::new(),
            transcript_path: path,
            started_at: chrono::Utc::now(),
            completed_at: None,
            status: None,
            total_tokens_in: input,
            total_tokens_out: 3_500,
            total_tokens_cached: 0,
            duration_ms: 0,
            pid: None,
            error: None,
        };
        let session = SessionRecord {
            provider_name: "openai-codex".into(),
            model: "gpt-6-astra".into(),
            agent_name: "a".into(),
            total_tokens_in: 400_000,
            total_tokens_out: 7_000,
            runs: vec![turn("run_a", a, 300_000), turn("run_b", b, 100_000)],
            ..test_session_record()
        };
        let pricing = PricingConfig::default();
        let price =
            rupu_config::pricing::lookup(&pricing, "openai-codex", "gpt-6-astra", "a").unwrap();
        let call = |input, output| rupu_config::CallTokens {
            input,
            output,
            ..Default::default()
        };
        let want = price.cost_usd_call(&call(300_000, 3_500)).usd
            + price.cost_usd_call(&call(100_000, 3_500)).usd;
        let got = session_total_cost(&session, &pricing).unwrap();
        assert!(!got.partial);
        assert!((got.usd - want).abs() < 1e-9, "{} vs {want}", got.usd);

        // The transcripts gone: the turns' totals are priced, and the 300k
        // turn could have crossed the 272k boundary — partial.
        let gone = SessionRecord {
            runs: vec![
                turn("run_a", tmp.path().join("missing_a.jsonl"), 300_000),
                turn("run_b", tmp.path().join("missing_b.jsonl"), 100_000),
            ],
            ..session.clone()
        };
        assert!(session_total_cost(&gone, &pricing).unwrap().partial);
    }

    #[test]
    fn retained_session_header_shows_coverage_indicator_when_cached() {
        let session = test_session_record();
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );

        // No cached summary → the header omits the coverage part entirely.
        // Asserted against the label actually rendered; checking for the word
        // "coverage" passed vacuously once the label was shortened, so it
        // proved nothing.
        assert!(!render_session_header_line(&session, &state, 160).contains("Cov "));

        // Once `maybe_refresh_coverage` has populated the cache, the header
        // renders `Cov <complete>/<total>` — shortened from
        // `coverage <n>/<m> concerns` in #303 when the context gauge was added.
        state.coverage_summary = Some((3, 7));
        let header = render_session_header_line(&session, &state, 160);
        assert!(header.contains("Cov 3/7"), "header was: {header}");
    }

    #[test]
    fn retained_session_rows_show_live_thinking_tokens_in_assistant_row() {
        let session = SessionRecord {
            status: SessionStatus::Running,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.current_run_started_at = Some(Utc::now());
        state.live_usage.input_tokens = 12;
        state.live_usage.output_tokens = 5;
        state.live_usage.cached_tokens = 2;
        state.activity = SessionActivity::Thinking;

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 120, 16);
        assert!(rows.iter().any(|row| row.contains("agent")));
        assert!(rows.iter().any(|row| row.contains("thinking")));
        assert!(rows.iter().any(|row| row.contains("00:00:")));
        assert!(rows.iter().any(|row| row.contains("⇡")));
        assert!(rows.iter().any(|row| row.contains("⇣")));
        assert!(rows.iter().any(|row| row.contains("⟳")));
        assert!(rows.iter().any(|row| row.contains("12")));
        assert!(rows.iter().any(|row| row.contains("5")));
        assert!(rows.iter().any(|row| row.contains("2")));
    }

    #[test]
    fn retained_session_prompt_line_omits_live_status_counters() {
        let session = SessionRecord {
            status: SessionStatus::Running,
            model: "gpt-5".into(),
            ..test_session_record()
        };
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.live_usage.input_tokens = 12;
        state.live_usage.output_tokens = 5;
        state.live_usage.cached_tokens = 2;
        state.activity = SessionActivity::Thinking;

        let line = render_session_prompt_line(&session, &state, 160);
        assert!(line.contains("issue-reader"));
        assert!(line.contains(" > "));
        assert!(!line.contains("thinking"));
        assert!(!line.contains("⇡"));
        assert!(!line.contains("⇣"));
        assert!(!line.contains("⟳"));
    }

    #[test]
    fn session_live_usage_writer_estimates_output_until_provider_snapshot() {
        let mut writer = SessionLiveUsageWriterState::new("openai", "gpt-5");
        assert!(writer.apply_event(&StreamEvent::TextDelta("hello there".into())));
        assert!(writer.usage.output_tokens > 0);
        assert!(writer.usage.output_tokens_estimated);

        assert!(
            writer.apply_event(&StreamEvent::UsageSnapshot(rupu_providers::types::Usage {
                input_tokens: 123,
                output_tokens: 7,
                cached_tokens: 9,
                cache_write_tokens: 0,
                cache_write_long_tokens: 0,
                cache_write_unreported: false,
                reasoning_tokens: 0,
            },))
        );
        assert_eq!(writer.usage.input_tokens, 123);
        assert_eq!(writer.usage.output_tokens, 7);
        assert_eq!(writer.usage.cached_tokens, 9);
        assert!(!writer.usage.output_tokens_estimated);
    }

    #[test]
    fn retained_session_compact_rows_include_usage_events() {
        let session = SessionRecord {
            status: SessionStatus::Idle,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_transcript_event(&TranscriptEvent::Usage {
            provider: "openai".into(),
            model: "gpt-5".into(),
            served_model: None,
            input_tokens: 12,
            output_tokens: 5,
            cached_tokens: 2,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: None,
        });

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 120, 12);
        assert!(rows.iter().any(|row| row.contains("usage")));
        assert!(rows.iter().any(|row| row.contains("in 12 out 5 cached 2")));
    }

    #[test]
    fn transcript_event_lines_full_keeps_more_assistant_text_than_focused() {
        let event = TranscriptEvent::AssistantMessage {
            content: "This is a longer assistant response that should stay fuller in full mode while focused mode truncates it.".into(),
            thinking: None,
        };
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let focused = transcript_event_lines(&event, LiveViewMode::Focused, &focused_prefs);
        let full = transcript_event_lines(&event, LiveViewMode::Full, &full_prefs);
        assert_eq!(focused.len(), 1);
        assert!(!full.is_empty());
        assert!(focused[0].text.contains("assistant"));
        assert!(full[0].text.contains("assistant"));
        assert!(full.len() >= focused.len());
    }

    #[test]
    fn transcript_event_lines_compact_keeps_assistant_body() {
        let event = TranscriptEvent::AssistantMessage {
            content: "## Summary\n\n- first\n- second".into(),
            thinking: None,
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let compact = transcript_event_lines(&event, LiveViewMode::Compact, &prefs);
        assert!(!compact.is_empty());
        assert!(compact[0].text.contains("assistant"));
        assert!(compact.len() > 1);
    }

    #[test]
    fn transcript_event_lines_thinking_full_body_and_redacted_marker() {
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let long = "x".repeat(300);
        let ev = TranscriptEvent::Thinking {
            text: Some(long.clone()),
            provider: "anthropic".into(),
            model: "m".into(),
            raw: serde_json::json!({}),
        };
        let full = transcript_event_lines(&ev, LiveViewMode::Full, &full_prefs);
        let joined: String = full.iter().map(|l| l.text.as_str()).collect();
        assert!(joined.contains(&long));

        let focused = transcript_event_lines(&ev, LiveViewMode::Focused, &focused_prefs);
        assert_eq!(focused.len(), 1);
        assert!(focused[0].text.len() < 300);

        let redacted = TranscriptEvent::Thinking {
            text: None,
            provider: "anthropic".into(),
            model: "m".into(),
            raw: serde_json::json!({}),
        };
        let lines = transcript_event_lines(&redacted, LiveViewMode::Full, &full_prefs);
        assert!(lines[0].text.contains("redacted reasoning"));
    }

    #[test]
    fn transcript_event_lines_v2_rows_exist_for_every_new_variant() {
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let cases: Vec<TranscriptEvent> = vec![
            TranscriptEvent::UserMessage {
                content: "do it".into(),
            },
            TranscriptEvent::Seed {
                message_count: 4,
                sha256: "abc".into(),
                source_transcript: None,
                messages: Some(serde_json::json!([])),
            },
            TranscriptEvent::Notice {
                kind: "context_trim".into(),
                message: "trimmed".into(),
            },
            TranscriptEvent::Compaction {
                seq: 1,
                summarized_messages: 8,
                backup_path: "/b".into(),
                messages: serde_json::json!([]),
            },
            TranscriptEvent::Outcome {
                turn_idx: 1,
                outcome: rupu_transcript::OutcomeRecord {
                    id: "oc_1".into(),
                    class: "refusal".into(),
                    severity: rupu_transcript::Severity::Error,
                    title: "refused · cyber".into(),
                    detail: Some("Declined for this example.".into()),
                    error_class: None,
                    wire: serde_json::Value::Null,
                },
            },
            TranscriptEvent::Recovery {
                outcome_id: "oc_1".into(),
                rung: 1,
                action: rupu_transcript::RecoveryAction::FellBack,
                attempt: None,
                budget: None,
                provider: Some("anthropic".into()),
                model: Some("claude-opus-4-8".into()),
                reason: None,
                merge_into_previous: false,
                continues_output: false,
            },
            TranscriptEvent::AssistantBlock {
                block: serde_json::json!({
                    "type": "fallback", "from_model": "model-a", "to_model": "model-b"
                }),
                abandoned: false,
            },
            TranscriptEvent::Unknown {
                tag: "future_event".into(),
                data: serde_json::Value::Null,
            },
            TranscriptEvent::SkillIndex {
                skills: vec![rupu_transcript::SkillIndexEntry {
                    name: "pdf".into(),
                    layer: "global".into(),
                    stamp: "ab".repeat(32),
                    preload: true,
                    indexed: false,
                    reason: "agent".into(),
                    shipped: false,
                }],
            },
            TranscriptEvent::SkillLoad {
                name: "pdf".into(),
                layer: "global".into(),
                content_hash: "cd".repeat(32),
                base_dir: "/h/skills/pdf".into(),
                via: "model".into(),
            },
        ];
        for ev in &cases {
            assert!(
                !transcript_event_lines(ev, LiveViewMode::Compact, &prefs).is_empty(),
                "no row for {ev:?} — silent drop"
            );
        }
        // The rows carry the text an operator needs, not just a placeholder.
        let rows = |ev: &TranscriptEvent| -> String {
            transcript_event_lines(ev, LiveViewMode::Compact, &prefs)
                .iter()
                .map(|l| l.text.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let find = |needle: &str| cases.iter().any(|ev| rows(ev).contains(needle));
        assert!(find("refused · cyber"));
        assert!(find("fell back to anthropic/claude-opus-4-8"));
        assert!(find("served by fallback · model-a → model-b"));
        assert!(find("unrecognized event · future_event"));
        assert!(find("1 skill: pdf (preloaded)"));
        assert!(find("loaded skill pdf (cdcdcdcdcdcd) via model"));
        assert!(transcript_event_lines(
            &TranscriptEvent::ThinkingDelta {
                content: "c".into()
            },
            LiveViewMode::Full,
            &prefs,
        )
        .is_empty());
    }

    #[test]
    fn push_transcript_event_thinking_renders_a_real_row_not_a_silent_drop() {
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_thinking.jsonl"),
            Some("run_thinking".into()),
            LiveViewMode::Full,
        );
        state.push_transcript_event(&TranscriptEvent::Thinking {
            text: Some("reasoning about the fix".into()),
            provider: "anthropic".into(),
            model: "m".into(),
            raw: serde_json::json!({}),
        });
        assert!(matches!(
            state.entries.last(),
            Some(SessionEntry::Thinking { .. })
        ));
    }

    #[test]
    fn render_session_entry_rows_assistant_bundled_thinking_follows_the_unified_policy() {
        let long = "x".repeat(300);
        let entry = SessionEntry::Assistant {
            content: "the fix".into(),
            thinking: Some(long.clone()),
            streaming: false,
        };
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let compact_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );

        // Focused (the `rupu session attach` default) must show the 96-char
        // thinking line — this is finding 1: it used to show nothing at all.
        let focused = render_session_entry_rows(
            &entry,
            false,
            LiveViewMode::Focused,
            &focused_prefs,
            200,
            None,
        );
        assert!(
            focused.iter().any(|row| row.contains("thinking")),
            "focused must show a thinking line: {focused:?}"
        );
        assert!(
            !focused.iter().any(|row| row.contains(&long)),
            "focused must not show the full body"
        );

        for (view_mode, prefs) in [
            (LiveViewMode::Compact, &compact_prefs),
            (LiveViewMode::Full, &full_prefs),
        ] {
            let rows = render_session_entry_rows(&entry, false, view_mode, prefs, 400, None);
            let joined = rows.join("\n");
            assert!(
                joined.contains(&long),
                "{view_mode:?} must show the full thinking body: {rows:?}"
            );
        }
    }

    #[test]
    fn render_session_entry_rows_standalone_thinking_follows_the_unified_policy() {
        let long = "x".repeat(300);
        let entry = SessionEntry::Thinking {
            text: Some(long.clone()),
            provider: "anthropic".into(),
            streaming: false,
        };
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );

        let focused = render_session_entry_rows(
            &entry,
            false,
            LiveViewMode::Focused,
            &focused_prefs,
            200,
            None,
        );
        assert!(focused.iter().any(|row| row.contains("thinking")));
        assert!(!focused.iter().any(|row| row.contains(&long)));

        let full =
            render_session_entry_rows(&entry, false, LiveViewMode::Full, &full_prefs, 400, None);
        assert!(full.join("\n").contains(&long));

        let redacted_entry = SessionEntry::Thinking {
            text: None,
            provider: "anthropic".into(),
            streaming: false,
        };
        let redacted = render_session_entry_rows(
            &redacted_entry,
            false,
            LiveViewMode::Full,
            &full_prefs,
            200,
            None,
        );
        assert!(redacted
            .iter()
            .any(|row| row.contains("redacted reasoning")));
    }

    #[test]
    fn thinking_deltas_accumulate_then_the_committed_event_replaces_them_without_duplication() {
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_thinking_delta.jsonl"),
            Some("run_thinking_delta".into()),
            LiveViewMode::Full,
        );
        state.push_transcript_event(&TranscriptEvent::ThinkingDelta {
            content: "reasoning ".into(),
        });
        state.push_transcript_event(&TranscriptEvent::ThinkingDelta {
            content: "about the fix".into(),
        });
        let thinking_entries_after_deltas = state
            .entries
            .iter()
            .filter(|e| matches!(e, SessionEntry::Thinking { .. }))
            .count();
        assert_eq!(
            thinking_entries_after_deltas, 1,
            "deltas must accumulate into one open entry, not one each"
        );
        match state.entries.last() {
            Some(SessionEntry::Thinking {
                text, streaming, ..
            }) => {
                assert_eq!(text.as_deref(), Some("reasoning about the fix"));
                assert!(
                    *streaming,
                    "still-accumulating entry must be marked streaming"
                );
            }
            other => panic!("expected an open SessionEntry::Thinking, got {other:?}"),
        }

        state.push_transcript_event(&TranscriptEvent::Thinking {
            text: Some("reasoning about the fix, finalized".into()),
            provider: "anthropic".into(),
            model: "m".into(),
            raw: serde_json::json!({}),
        });
        let thinking_entries_after_commit = state
            .entries
            .iter()
            .filter(|e| matches!(e, SessionEntry::Thinking { .. }))
            .count();
        assert_eq!(
            thinking_entries_after_commit, 1,
            "the committed event must replace the accumulated entry, not add a second one"
        );
        match state.entries.last() {
            Some(SessionEntry::Thinking {
                text,
                provider,
                streaming,
            }) => {
                assert_eq!(text.as_deref(), Some("reasoning about the fix, finalized"));
                assert_eq!(provider, "anthropic");
                assert!(!*streaming, "commit must finalize streaming");
            }
            other => panic!("expected a finalized SessionEntry::Thinking, got {other:?}"),
        }
    }

    #[test]
    fn transcript_event_lines_full_expands_json_tool_results() {
        let event = TranscriptEvent::ToolResult {
            output: "{\"status\":\"ok\",\"items\":[1,2]}".into(),
            error: None,
            duration_ms: 12,
            call_id: "call_123".into(),
            structured: None,
        };
        let focused_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let full_prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let focused = transcript_event_lines(&event, LiveViewMode::Focused, &focused_prefs);
        let full = transcript_event_lines(&event, LiveViewMode::Full, &full_prefs);
        assert_eq!(focused.len(), 1);
        assert!(full.len() > 1);
        assert!(full[0].text.contains("json payload"));
    }

    #[test]
    fn transcript_event_lines_compact_previews_tool_result_payload() {
        let event = TranscriptEvent::ToolResult {
            output: "line1\nline2\nline3\nline4\nline5\nline6\n".into(),
            error: None,
            duration_ms: 12,
            call_id: "call_123".into(),
            structured: None,
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let compact = transcript_event_lines(&event, LiveViewMode::Compact, &prefs);
        assert_eq!(compact.len(), 1);
        assert!(compact[0].text.contains("tool result"));
        assert!(!compact.iter().any(|line| line.text.contains("line1")));
    }

    #[test]
    fn assistant_delta_merges_into_single_streaming_assistant_entry() {
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );

        state.push_transcript_event(&TranscriptEvent::AssistantDelta {
            content: "Hello".into(),
        });
        state.push_transcript_event(&TranscriptEvent::AssistantDelta {
            content: " world".into(),
        });
        state.push_transcript_event(&TranscriptEvent::Usage {
            provider: "openai".into(),
            model: "gpt-5".into(),
            served_model: None,
            input_tokens: 10,
            output_tokens: 4,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: None,
        });
        state.push_transcript_event(&TranscriptEvent::AssistantMessage {
            content: "Hello world".into(),
            thinking: None,
        });

        assert_eq!(state.entries.len(), 2);
        match &state.entries[0] {
            SessionEntry::Assistant {
                content, streaming, ..
            } => {
                assert_eq!(content, "Hello world");
                assert!(!streaming);
            }
            other => panic!("expected assistant entry, got {other:?}"),
        }
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for inner in chars.by_ref() {
                    if inner == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn retained_session_agent_block_renders_glyph_and_rail() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_user_prompt("hello there", None, false);
        state.push_transcript_event(&TranscriptEvent::AssistantMessage {
            content: "hi from the agent".into(),
            thinking: None,
        });

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 96, 20);
        let plain: Vec<String> = rows.iter().map(|row| strip_ansi(row)).collect();

        // Role header has the new label and the Active status glyph.
        assert!(plain.iter().any(|row| row.starts_with("●  agent")));
        // Agent body rows wear the colored rail.
        assert!(plain
            .iter()
            .any(|row| row.starts_with("│ hi from the agent")));
        // User prompt has the brand glyph and matching rail.
        assert!(plain.iter().any(|row| row.starts_with("▸  you")));
        assert!(plain.iter().any(|row| row.starts_with("│ hello there")));
        // Old label and old indent are gone.
        assert!(!plain.iter().any(|row| row.starts_with("assistant")));
        assert!(!plain
            .iter()
            .any(|row| row.starts_with("  hi from the agent")));
    }

    #[test]
    fn retained_session_streaming_agent_block_uses_working_glyph() {
        let session = test_session_record();
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_transcript_event(&TranscriptEvent::AssistantDelta {
            content: "streaming chunk".into(),
        });

        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 96, 20);
        let plain: Vec<String> = rows.iter().map(|row| strip_ansi(row)).collect();

        // While streaming, the agent header carries the Working glyph (◐).
        assert!(plain.iter().any(|row| row.starts_with("◐  agent")));
        assert!(plain.iter().any(|row| row.starts_with("│ streaming chunk")));
    }

    /// `MessageRoot::liveness` reads a projection of `session.json`; this
    /// pins it to the record `rupu session` writes.
    #[test]
    fn a_message_root_reads_the_session_record_live_unless_stopped_or_archived() {
        use rupu_runtime::services::operator::{Liveness, MessageRoot, RootKind};
        let tmp = tempfile::tempdir().unwrap();
        let g = tmp.path();
        let never = |_: u32| false;
        let mut rec = test_session_record();
        for (status, live) in [
            (SessionStatus::Idle, true),
            (SessionStatus::Running, true),
            (SessionStatus::Failed, true),
            (SessionStatus::Stopped, false),
        ] {
            rec.status = status;
            write_session(g, SessionScope::Active, &rec).unwrap();
            let root = MessageRoot::resolve(g, &rec.session_id).unwrap();
            assert_eq!(root.kind, RootKind::Session);
            assert_eq!(
                root.liveness(g, &never) == Liveness::Live,
                live,
                "{status:?}"
            );
        }

        rec.session_id = "ses_test02".into();
        rec.status = SessionStatus::Idle;
        write_session(g, SessionScope::Archived, &rec).unwrap();
        let root = MessageRoot::resolve(g, "ses_test02").unwrap();
        assert_eq!(
            root.liveness(g, &never),
            Liveness::NotLive("session `ses_test02` is archived".into())
        );
    }

    #[test]
    fn legacy_session_record_loads_without_codename() {
        let mut v = serde_json::to_value(test_session_record()).unwrap();
        v.as_object_mut().unwrap().remove("codename");
        let rec: SessionRecord = serde_json::from_value(v).unwrap();
        assert!(rec.codename.is_none());
    }

    pub(super) fn test_session_record() -> SessionRecord {
        SessionRecord {
            exact_global_agent: None,
            version: SessionRecord::VERSION,
            session_id: "ses_test01".into(),
            agent_name: "issue-reader".into(),
            builtin_harness: false,
            builtin_tools_preset: None,
            scoped_reads_version: None,
            skill_preset: None,
            skill_preset_diagnostics: Vec::new(),
            codename: None,
            description: Some("Persistent issue reader".into()),
            provider_name: "anthropic".into(),
            auth_mode: None,
            model: "claude-sonnet-4-6".into(),
            agent_system_prompt: "You are a test agent.".into(),
            agent_tools: Some(vec!["read_file".into()]),
            tool_ceiling: None,
            mcp_tools: None,
            messaging: None,
            max_turns: 50,
            permission_mode: "bypass".into(),
            no_stream: false,
            anthropic_oauth_prefix: None,
            anthropic_prompt_cache: None,
            effort: None,
            thinking_display: None,
            context_window: None,
            output_format: None,
            output_schema: None,
            anthropic_task_budget: None,
            anthropic_context_management: None,
            anthropic_speed: None,
            cyber: None,
            dispatchable_agents: None,
            dispatchable_workflows: None,
            findings_profile: None,
            engagement_profiles: Vec::new(),
            workspace_id: "ws_test".into(),
            workspace_path: PathBuf::from("/tmp/repo"),
            project_root: Some(PathBuf::from("/tmp/repo")),
            launch_dir: None,
            transcripts_dir: PathBuf::from("/tmp/repo/.rupu/transcripts"),
            repo_ref: Some("github:Section9Labs/rupu".into()),
            issue_ref: Some("github:Section9Labs/rupu/issues/42".into()),
            target: Some("github:Section9Labs/rupu/issues/42".into()),
            workspace_strategy: Some("direct_checkout".into()),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            archived_at: None,
            status: SessionStatus::Running,
            active_run_id: Some("run_live123".into()),
            active_transcript_path: Some(PathBuf::from(
                "/tmp/repo/.rupu/transcripts/run_live123.jsonl",
            )),
            active_pid: Some(1234),
            worker_pid: Some(1234),
            worker_binary_mtime: None,
            last_run_id: Some("run_prev123".into()),
            last_transcript_path: Some(PathBuf::from(
                "/tmp/repo/.rupu/transcripts/run_prev123.jsonl",
            )),
            last_error: None,
            total_turns: 3,
            total_tokens_in: 120,
            total_tokens_out: 45,
            total_tokens_cached: 18,
            message_history: Vec::new(),
            runs: vec![SessionRunRecord {
                managed_ownership_recorded: false,
                managed_owner: None,
                run_id: "run_prev123".into(),
                prompt: "Summarize the issue.".into(),
                transcript_path: PathBuf::from("/tmp/repo/.rupu/transcripts/run_prev123.jsonl"),
                started_at: Utc::now(),
                completed_at: Some(Utc::now()),
                status: Some(RunStatus::Ok),
                total_tokens_in: 100,
                total_tokens_out: 40,
                total_tokens_cached: 15,
                duration_ms: 1234,
                pid: None,
                error: None,
            }],
            concerns: None,
            max_tokens: None,
            context_window_tokens: None,
            compact_at_percent: None,
            model_limits: None,
            history_source_transcript: None,
            customer: None,
            skill_index: Vec::new(),
            skill_prompt: None,
            loaded_skills: Vec::new(),
            unseen_messages: Vec::new(),
        }
    }

    /// Spec 2026-09-30 §6.5: compaction reads the limits the session's first
    /// turn resolved (incl. a learned/observed one) first, else the agent pin,
    /// else nothing / the default percentage. The stored value already reflects
    /// the pin (`resolve` applies pins first), so it wins whenever it exists.
    #[test]
    fn effective_limits_prefer_the_resolved_value_then_the_pin() {
        let mut s = test_session_record();
        assert_eq!(s.effective_context_window(), None);
        assert_eq!(
            s.effective_compact_at_percent(),
            rupu_providers::model_limits::DEFAULT_COMPACT_AT_PERCENT
        );

        s.model_limits = Some(rupu_providers::model_limits::ModelLimits::unknown());
        assert_eq!(
            s.effective_context_window(),
            None,
            "resolved-but-unknown input stays unknown"
        );

        s.model_limits = Some(
            rupu_providers::model_limits::ModelLimits::unknown()
                .with_input(300_000)
                .with_percent(70),
        );
        assert_eq!(s.effective_context_window(), Some(300_000));
        assert_eq!(s.effective_compact_at_percent(), 70);

        // A pin recorded at session start does not outrank the stored value.
        s.context_window_tokens = Some(1_000);
        s.compact_at_percent = Some(50);
        assert_eq!(s.effective_context_window(), Some(300_000));
        assert_eq!(s.effective_compact_at_percent(), 70);
    }

    /// Manual compaction (`session compact`, the worker's compact request)
    /// sizes its recent-history budget from the same threshold a run compacts
    /// at — the headroom rule included (spec 2026-09-30 §6.4) — built from the
    /// session's effective limits.
    #[test]
    fn compaction_threshold_applies_the_headroom_rule_to_the_effective_limits() {
        use rupu_providers::model_limits::ModelLimits;
        let mut s = test_session_record();
        assert_eq!(
            s.compaction_threshold(None),
            None,
            "nothing known or pinned"
        );

        s.model_limits = Some(ModelLimits::fixed(200_000, 64_000));
        assert_eq!(s.compaction_threshold(None), Some(136_000), "not 160,000");
        // `--window` replaces the input side only: min(80,000, 100,000 − 64,000).
        assert_eq!(s.compaction_threshold(Some(100_000)), Some(36_000));

        let mut separate = ModelLimits::fixed(200_000, 64_000);
        separate.output_shares_context = false;
        s.model_limits = Some(separate);
        assert_eq!(
            s.compaction_threshold(None),
            Some(160_000),
            "no headroom rule when output has its own budget"
        );

        // Nothing stored: the agent pins.
        s.model_limits = None;
        s.context_window_tokens = Some(1_000_000);
        s.max_tokens = Some(600_000);
        s.compact_at_percent = Some(50);
        assert_eq!(s.compaction_threshold(None), Some(400_000));
    }

    /// An overflow lowered the input limit mid-session and the run stored it
    /// as `Observed`; the gauge and manual compaction must follow it, not the
    /// larger agent pin the session started with.
    #[test]
    fn a_learned_input_limit_outranks_the_larger_agent_pin() {
        use rupu_providers::model_limits::{Limit, LimitSource, ModelLimits};
        let mut s = test_session_record();
        s.context_window_tokens = Some(1_000_000);
        let mut limits = ModelLimits::unknown().with_input(1_000_000);
        limits.input = Limit::new(200_000, LimitSource::Observed);
        s.model_limits = Some(limits);
        assert_eq!(s.effective_context_window(), Some(200_000));
    }

    /// Without stored limits (a record from before limits were stored, or a
    /// turn that never completed) the agent pin still applies.
    #[test]
    fn the_agent_pin_applies_when_no_limits_are_stored() {
        let mut s = test_session_record();
        s.context_window_tokens = Some(1_000_000);
        s.compact_at_percent = Some(60);
        s.model_limits = None;
        assert_eq!(s.effective_context_window(), Some(1_000_000));
        assert_eq!(s.effective_compact_at_percent(), 60);

        // Stored limits whose input is unknown fall back to the pin too.
        s.model_limits = Some(rupu_providers::model_limits::ModelLimits::unknown());
        assert_eq!(s.effective_context_window(), Some(1_000_000));
    }

    /// A 0 pin is no limit (spec 2026-09-30 §5: `resolve` ignores it too):
    /// it must not become a 0-token window for the gauge or manual compaction.
    #[test]
    fn a_zero_pin_is_not_an_input_limit() {
        let mut s = test_session_record();
        s.model_limits = None;
        s.context_window_tokens = Some(0);
        s.max_tokens = Some(0);
        assert_eq!(s.effective_context_window(), None);
        assert_eq!(s.compaction_threshold(None), None);
        // With `--window`, a 0 output pin doesn't zero the headroom either.
        assert_eq!(s.compaction_threshold(Some(100_000)), Some(80_000));
    }

    /// Stored limits that resolved nothing (`ModelLimits::unknown()`, from a
    /// transient first-turn failure) carry only the DEFAULT percentage — not
    /// a decision. The agent's `compactAtPercent` pin must win over it.
    #[test]
    fn an_unresolved_stored_percent_does_not_outrank_the_agent_pin() {
        let mut s = test_session_record();
        s.compact_at_percent = Some(60);
        s.model_limits = Some(rupu_providers::model_limits::ModelLimits::unknown());
        assert_eq!(s.effective_compact_at_percent(), 60);
        // No pin: the default.
        s.compact_at_percent = None;
        assert_eq!(
            s.effective_compact_at_percent(),
            rupu_providers::model_limits::DEFAULT_COMPACT_AT_PERCENT
        );
        // Resolved stored limits keep their own percentage (which already
        // reflects the pin — `resolve` applies pins first).
        s.compact_at_percent = Some(60);
        s.model_limits =
            Some(rupu_providers::model_limits::ModelLimits::fixed(1_000, 100).with_percent(70));
        assert_eq!(s.effective_compact_at_percent(), 70);
    }

    /// An older session record on disk has no `model_limits`; it must still
    /// load (and resolve on its next turn), and a stored value round-trips.
    #[test]
    fn session_record_without_model_limits_still_loads_and_roundtrips() {
        let mut v = serde_json::to_value(test_session_record()).unwrap();
        v.as_object_mut().unwrap().remove("model_limits");
        let loaded: SessionRecord = serde_json::from_value(v).unwrap();
        assert!(loaded.model_limits.is_none());

        let mut with = test_session_record();
        with.model_limits = Some(
            rupu_providers::model_limits::ModelLimits::unknown()
                .with_input(200_000)
                .with_output(64_000),
        );
        let json = serde_json::to_string(&with).unwrap();
        let back: SessionRecord = serde_json::from_str(&json).unwrap();
        let l = back.model_limits.expect("stored limits survive a reload");
        assert_eq!(l.input.tokens, Some(200_000));
        assert_eq!(l.output.tokens, Some(64_000));
    }

    /// Every turn records the customer its directory is assigned to NOW —
    /// on its own transcript's `run_start` (an explicit `null` when none)
    /// and on the session record — so a turn that ran with no customer
    /// stays "none" after the project is assigned, while the next turn runs
    /// under the new customer (spec: reassigning a project never rewrites
    /// history).
    #[tokio::test]
    async fn turns_record_their_customer_and_follow_a_reassignment() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).expect("create global dir");
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(project.join(".rupu")).expect("create project");
        let store = rupu_workspace::CustomerStore::new(&global);
        store
            .create(
                "acme",
                &rupu_workspace::NewCustomer {
                    name: "Acme".into(),
                    ..Default::default()
                },
            )
            .expect("create customer");
        // Register the project (and learn its workspace id), unassigned.
        let ws = store
            .assign("acme", rupu_workspace::ProjectRef::Path(&project))
            .expect("register project");
        store
            .unassign(rupu_workspace::ProjectRef::Path(&project))
            .expect("unassign project");

        let mut record = test_session_record();
        record.session_id = "ses_customer_turns01".into();
        record.workspace_id = ws.id.clone();
        record.workspace_path = project.clone();
        record.launch_dir = Some(project.clone());
        record.project_root = Some(project.clone());
        record.customer = None;
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        record.message_history = Vec::new();
        record.runs = Vec::new();
        write_session(&global, SessionScope::Active, &record).expect("write session");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "AssistantText": { "text": "ack", "stop": "end_turn" } }]"#,
        );
        let turn = |run_id: &str| RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: run_id.into(),
            prompt: "hi".into(),
            operator_skills: Vec::new(),
        };
        // Turn 1 with the project unassigned; then assign it; turn 2.
        let first = run_turn(turn("run_customer_1")).await;
        let after_first = read_session(&global, &record.session_id).expect("read").0;
        store
            .assign("acme", rupu_workspace::ProjectRef::Path(&project))
            .expect("assign project");
        let second = run_turn(turn("run_customer_2")).await;
        let after_second = read_session(&global, &record.session_id).expect("read").0;

        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        first.expect("turn 1 completes");
        second.expect("turn 2 completes");

        assert_eq!(after_first.customer, Some(None), "recorded none");
        assert_eq!(after_second.customer, Some(Some("acme".to_string())));
        let head = |run_id: &str| {
            JsonlReader::head(record.transcripts_dir.join(format!("{run_id}.jsonl")))
                .expect("transcript head")
        };
        let (h1, h2) = (head("run_customer_1"), head("run_customer_2"));
        assert_eq!(h1.customer, Some(None), "turn 1 recorded an explicit null");
        assert_eq!(h2.customer, Some(Some("acme".to_string())));

        // Attributed now (project assigned to acme, session record acme):
        // turn 1 stays none — neither the session's latest customer nor the
        // current assignment re-attributes it — and turn 2 is acme.
        let mut lookup = rupu_cp::customers::CustomerLookup::new(store.clone());
        let attribute = |lookup: &mut rupu_cp::customers::CustomerLookup,
                         h: &rupu_transcript::RunHead| {
            let (field, inherited) =
                rupu_cp::customers::session_turn_customer(&h.customer, &after_second.customer);
            lookup
                .attribute(rupu_transcript::Recorded::of(&field), &h.workspace_id)
                .unwrap()
                .inherited(inherited)
        };
        let a1 = attribute(&mut lookup, &h1);
        assert_eq!((a1.slug, a1.derived), (None, false));
        let a2 = attribute(&mut lookup, &h2);
        assert_eq!((a2.slug.as_deref(), a2.derived), (Some("acme"), false));
    }

    /// A turn persists its customer on the session record BEFORE it runs, so
    /// a turn that fails before its finalize still leaves the record showing
    /// the customer that turn resolved, not the previous turn's.
    #[tokio::test]
    async fn a_turn_that_fails_early_still_records_its_customer() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).expect("create global dir");
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(project.join(".rupu")).expect("create project");
        let store = rupu_workspace::CustomerStore::new(&global);
        store
            .create(
                "acme",
                &rupu_workspace::NewCustomer {
                    name: "Acme".into(),
                    ..Default::default()
                },
            )
            .expect("create customer");
        store
            .assign("acme", rupu_workspace::ProjectRef::Path(&project))
            .expect("assign project");

        let mut record = test_session_record();
        record.session_id = "ses_customer_early01".into();
        record.workspace_path = project.clone();
        record.launch_dir = Some(project.clone());
        record.project_root = Some(project.clone());
        // The previous turn ran with no customer.
        record.customer = Some(None);
        // A provider that can't be built fails the turn before it runs.
        record.provider_name = "no-such-provider".into();
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        record.message_history = Vec::new();
        record.runs = Vec::new();
        write_session(&global, SessionScope::Active, &record).expect("write session");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        let result = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_customer_early".into(),
            prompt: "hi".into(),
            operator_skills: Vec::new(),
        })
        .await;
        let after = read_session(&global, &record.session_id).expect("read").0;
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        assert!(result.is_err(), "the turn fails before running");
        assert_eq!(after.customer, Some(Some("acme".to_string())));
    }

    /// 3j (transcript fidelity plan 1): the session worker's send path
    /// must thread the PREVIOUS turn's transcript path into the new
    /// `AgentRunOpts::seed_source` field instead of re-embedding
    /// `message_history` inline on every turn — the O(n²) growth that
    /// field exists to break. Drives two real turns through `run_turn`
    /// (the exact function the detached worker invokes per turn) against
    /// the `RUPU_MOCK_PROVIDER_SCRIPT` test-only provider seam, so the
    /// assertion covers the real wiring rather than a reimplementation
    /// of it. Task 3 extends this same test with the end-to-end
    /// assertion that `rupu_agent::replay::reconstruct_transcript` on
    /// turn 2's transcript returns the full two-turn conversation — that
    /// function doesn't exist yet at this step.
    #[tokio::test]
    async fn second_turn_seeds_from_first_turns_transcript_by_reference() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).expect("create global dir");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace dir");

        let mut record = test_session_record();
        record.session_id = "ses_seed_wiring01".into();
        record.workspace_path = workspace;
        // Keep this run entirely local — no project-level config.toml, no
        // real repo/issue metadata to resolve.
        record.project_root = None;
        record.repo_ref = None;
        record.issue_ref = None;
        record.target = None;
        record.workspace_strategy = None;
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        record.message_history = Vec::new();
        record.active_run_id = None;
        record.active_transcript_path = None;
        record.active_pid = None;
        record.worker_pid = None;
        record.last_run_id = None;
        record.last_transcript_path = None;
        record.runs = Vec::new();
        record.total_turns = 0;
        record.total_tokens_in = 0;
        record.total_tokens_out = 0;
        record.total_tokens_cached = 0;
        write_session(&global, SessionScope::Active, &record).expect("write session");

        let transcript_1 = record.transcripts_dir.join("run_seed_wiring_1.jsonl");
        let transcript_2 = record.transcripts_dir.join("run_seed_wiring_2.jsonl");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "AssistantText": { "text": "ack", "stop": "end_turn" } }]"#,
        );

        let turn1 = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_seed_wiring_1".into(),
            prompt: "first prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;
        let turn2 = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_seed_wiring_2".into(),
            prompt: "second prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;

        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }

        turn1.expect("turn 1 completes");
        turn2.expect("turn 2 completes");

        let (after, _) = read_session(&global, &record.session_id).expect("read session");
        assert_eq!(
            after.status,
            SessionStatus::Idle,
            "both turns must succeed against the mock provider: {after:?}"
        );
        assert!(
            after.model_limits.is_some(),
            "a finished turn must persist the run's final limits on the session (spec §6.5)"
        );
        assert!(
            transcript_1.is_file(),
            "turn 1 must have written a transcript"
        );

        let events: Vec<TranscriptEvent> = JsonlReader::iter(&transcript_2)
            .expect("open turn 2 transcript")
            .filter_map(Result::ok)
            .collect();
        let (source_transcript, messages) = events
            .iter()
            .find_map(|e| match e {
                TranscriptEvent::Seed {
                    source_transcript,
                    messages,
                    ..
                } => Some((source_transcript.clone(), messages.clone())),
                _ => None,
            })
            .expect("turn 2 transcript must contain a Seed event");
        assert_eq!(
            source_transcript,
            Some(transcript_1.display().to_string()),
            "turn 2's seed must reference turn 1's transcript path, not re-embed it"
        );
        assert!(
            messages.is_none(),
            "a referenced seed must not also carry an inline copy of the messages"
        );

        // End-to-end: replay resolves the reference chain (turn 2's Seed ->
        // turn 1's transcript) and rebuilds the full two-turn conversation,
        // not just turn 2's own slice of it.
        let full = rupu_agent::replay::reconstruct_transcript(&transcript_2)
            .expect("turn 2 transcript reconstructs via the seed chain");
        assert_eq!(
            serde_json::to_value(&full).unwrap(),
            serde_json::to_value(vec![
                Message::user("first prompt"),
                Message::assistant("ack"),
                Message::user("second prompt"),
                Message::assistant("ack"),
            ])
            .unwrap(),
            "replay must reconstruct the full two-turn conversation across the seed reference"
        );
    }

    /// A turn a server-side fallback served carries a `fallback` block (and
    /// may carry blocks rupu does not model) in its assistant message. Both
    /// are written to the transcript as `assistant_block` events and folded
    /// back by replay (spec 2026-10-01 §4.5, §5.4), so the turn's transcript
    /// replays to exactly `message_history`: the next turn seeds from it by
    /// reference and the seed hash verifies.
    #[tokio::test]
    async fn fallback_served_turn_seeds_the_next_turn_by_reference() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).expect("create global dir");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace dir");

        let mut record = test_session_record();
        record.session_id = "ses_seed_fallback01".into();
        record.workspace_path = workspace;
        record.project_root = None;
        record.repo_ref = None;
        record.issue_ref = None;
        record.target = None;
        record.workspace_strategy = None;
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        record.message_history = Vec::new();
        record.history_source_transcript = None;
        record.active_run_id = None;
        record.active_transcript_path = None;
        record.active_pid = None;
        record.worker_pid = None;
        record.last_run_id = None;
        record.last_transcript_path = None;
        record.runs = Vec::new();
        record.total_turns = 0;
        record.total_tokens_in = 0;
        record.total_tokens_out = 0;
        record.total_tokens_cached = 0;
        write_session(&global, SessionScope::Active, &record).expect("write session");

        let transcript_1 = record.transcripts_dir.join("run_seed_fb_1.jsonl");
        let transcript_2 = record.transcripts_dir.join("run_seed_fb_2.jsonl");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);

        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "Reply": {
                "content": [
                    { "type": "fallback", "from_model": "model-a", "to_model": "model-b" },
                    { "type": "unknown", "provider": "anthropic", "raw": { "type": "lantern_note", "glow": 2 } },
                    { "type": "text", "text": "served answer" }
                ],
                "stop": {
                    "reason": "end_turn",
                    "wire": { "provider": "anthropic", "value": "end_turn" },
                    "served_by": { "model": "model-b", "hops": [{ "from_model": "model-a", "to_model": "model-b" }] }
                }
            } }]"#,
        );
        let turn1 = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_seed_fb_1".into(),
            prompt: "first prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;
        turn1.expect("turn 1 completes");

        let (after_turn1, _) =
            read_session(&global, &record.session_id).expect("read session after turn 1");
        assert_eq!(after_turn1.status, SessionStatus::Idle, "{after_turn1:?}");
        assert_eq!(
            after_turn1.history_source_transcript,
            Some(transcript_1.clone())
        );
        assert!(
            rupu_agent::replay::replays_to(&transcript_1, &after_turn1.message_history),
            "the fallback-served turn's transcript replays to its message_history"
        );

        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "AssistantText": { "text": "ack2", "stop": "end_turn" } }]"#,
        );
        let turn2 = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_seed_fb_2".into(),
            prompt: "second prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        turn2.expect("turn 2 completes");

        let seed_source = JsonlReader::iter(&transcript_2)
            .expect("open turn 2 transcript")
            .filter_map(Result::ok)
            .find_map(|e| match e {
                TranscriptEvent::Seed {
                    source_transcript, ..
                } => Some(source_transcript),
                _ => None,
            })
            .expect("turn 2 has a Seed event");
        assert_eq!(
            seed_source,
            Some(transcript_1.display().to_string()),
            "turn 2 seeds from turn 1 by reference"
        );
        // The seed hash verifies: replay resolves the chain.
        let full = rupu_agent::replay::reconstruct_transcript(&transcript_2)
            .expect("turn 2 reconstructs via the seed chain");
        assert_eq!(full.len(), 4, "{full:?}");
        assert_eq!(
            full[1].content,
            vec![
                rupu_providers::types::ContentBlock::Fallback {
                    from_model: "model-a".into(),
                    to_model: "model-b".into(),
                },
                rupu_providers::types::ContentBlock::Unknown {
                    provider: Some("anthropic".into()),
                    raw: serde_json::json!({ "type": "lantern_note", "glow": 2 }),
                },
                rupu_providers::types::ContentBlock::Text {
                    text: "served answer".into(),
                },
            ]
        );
    }

    /// A failed turn keeps its prompt and any completed tool work (spec
    /// 2026-10-01 response-outcomes §7.3): `message_history` becomes the
    /// conversation as it stood when the turn failed (`RunExit.messages`),
    /// and the turn's own transcript — which replays to exactly that — is
    /// the next turn's seed source.
    ///
    /// The I-1 hazard (transcript fidelity plan 1) still holds the other way
    /// round: a seed source must replay to `message_history` byte-exact, or
    /// the next turn's replay fails with a `SeedHashMismatch`. Drives three
    /// real turns through `run_turn`: turn 1 succeeds, turn 2 fails outright
    /// (`ProviderError`, scripted via `RUPU_MOCK_PROVIDER_SCRIPT`), turn 3
    /// succeeds. Turn 3 references turn 2's transcript, and replay rebuilds
    /// all three prompts — turn 2's included — with no hash mismatch.
    #[tokio::test]
    async fn failed_turn_does_not_poison_next_turns_seed_chain() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).expect("create global dir");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace dir");

        let mut record = test_session_record();
        record.session_id = "ses_seed_fail01".into();
        record.workspace_path = workspace;
        record.project_root = None;
        record.repo_ref = None;
        record.issue_ref = None;
        record.target = None;
        record.workspace_strategy = None;
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        record.message_history = Vec::new();
        record.history_source_transcript = None;
        record.active_run_id = None;
        record.active_transcript_path = None;
        record.active_pid = None;
        record.worker_pid = None;
        record.last_run_id = None;
        record.last_transcript_path = None;
        record.runs = Vec::new();
        record.total_turns = 0;
        record.total_tokens_in = 0;
        record.total_tokens_out = 0;
        record.total_tokens_cached = 0;
        write_session(&global, SessionScope::Active, &record).expect("write session");

        let transcript_1 = record.transcripts_dir.join("run_seed_fail_1.jsonl");
        let transcript_2 = record.transcripts_dir.join("run_seed_fail_2.jsonl");
        let transcript_3 = record.transcripts_dir.join("run_seed_fail_3.jsonl");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);

        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "AssistantText": { "text": "ack", "stop": "end_turn" } }]"#,
        );
        let turn1 = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_seed_fail_1".into(),
            prompt: "first prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;

        turn1.expect("turn 1 completes");

        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "ProviderError": "boom" }]"#,
        );
        let turn2 = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_seed_fail_2".into(),
            prompt: "second prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;
        // `run_turn` records a failed agent run in the session's own
        // bookkeeping rather than propagating a Rust-level error — the
        // worker process keeps running so later turns can still be sent.
        turn2.expect("turn 2 (failing) completes without propagating a Rust-level error");

        let (after_turn2, _) =
            read_session(&global, &record.session_id).expect("read session after turn 2");
        assert_eq!(
            after_turn2.status,
            SessionStatus::Failed,
            "turn 2 must be recorded as failed: {after_turn2:?}"
        );
        assert_eq!(
            serde_json::to_value(&after_turn2.message_history).unwrap(),
            serde_json::to_value(vec![
                Message::user("first prompt"),
                Message::assistant("ack"),
                Message::user("second prompt"),
            ])
            .unwrap(),
            "a failed turn keeps its prompt in message_history"
        );
        assert_eq!(
            after_turn2.history_source_transcript,
            Some(transcript_2.clone()),
            "a failed turn's own transcript replays to its message_history"
        );
        assert!(
            after_turn2
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("boom") && e.contains("send another message")),
            "{:?}",
            after_turn2.last_error
        );
        let turn_2_seed = JsonlReader::iter(&transcript_2)
            .expect("open turn 2 transcript")
            .filter_map(Result::ok)
            .find_map(|e| match e {
                TranscriptEvent::Seed {
                    source_transcript, ..
                } => source_transcript,
                _ => None,
            });
        assert_eq!(
            turn_2_seed,
            Some(transcript_1.display().to_string()),
            "turn 2 seeds from turn 1"
        );

        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "AssistantText": { "text": "ack3", "stop": "end_turn" } }]"#,
        );
        let turn3 = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_seed_fail_3".into(),
            prompt: "third prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;

        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }

        turn3.expect("turn 3 completes");

        let (after_turn3, _) =
            read_session(&global, &record.session_id).expect("read session after turn 3");
        assert_eq!(
            after_turn3.status,
            SessionStatus::Idle,
            "turn 3 must succeed against the mock provider: {after_turn3:?}"
        );

        let events: Vec<TranscriptEvent> = JsonlReader::iter(&transcript_3)
            .expect("open turn 3 transcript")
            .filter_map(Result::ok)
            .collect();
        let (source_transcript, messages) = events
            .iter()
            .find_map(|e| match e {
                TranscriptEvent::Seed {
                    source_transcript,
                    messages,
                    ..
                } => Some((source_transcript.clone(), messages.clone())),
                _ => None,
            })
            .expect("turn 3 transcript must contain a Seed event");
        assert_eq!(
            source_transcript,
            Some(transcript_2.display().to_string()),
            "turn 3 seeds from the failed turn's transcript"
        );
        assert!(
            messages.is_none(),
            "a referenced seed must not also carry an inline copy of the messages"
        );

        // End-to-end: replay must succeed (no SeedHashMismatch) across
        // turn 3 -> turn 2 -> turn 1. Turn 2's prompt was never answered, so
        // turn 3's prompt joins that trailing user turn.
        let full = rupu_agent::replay::reconstruct_transcript(&transcript_3)
            .expect("turn 3 transcript reconstructs cleanly via the seed chain");
        let mut unanswered = Message::user("second prompt");
        unanswered
            .content
            .push(rupu_providers::types::ContentBlock::Text {
                text: "third prompt".to_string(),
            });
        assert_eq!(
            serde_json::to_value(&full).unwrap(),
            serde_json::to_value(vec![
                Message::user("first prompt"),
                Message::assistant("ack"),
                unanswered,
                Message::assistant("ack3"),
            ])
            .unwrap(),
            "replay keeps turn 2's prompt — it joined message_history"
        );
    }

    /// A session's agent stays joined between turns; stopping or archiving
    /// the session ends it, so the roster stops showing it live.
    #[tokio::test]
    async fn stopping_or_archiving_a_session_ends_its_participants() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let global = tmp.path().join("global");
        let left = |id: &str, scope: SessionScope| -> Vec<(String, bool, String)> {
            let space = session_dir(&global, scope, id).join("messages");
            let roster = rupu_fleet::Bus::open(&space, "operator").roster().unwrap();
            let status = std::fs::read_to_string(space.join("participants.jsonl"))
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str::<rupu_fleet::ParticipantEvent>(l).ok())
                .filter_map(|e| match e {
                    rupu_fleet::ParticipantEvent::Left { status, .. } => Some(status),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(",");
            roster
                .participants()
                .map(|p| (p.address.clone(), p.live, status.clone()))
                .collect()
        };
        for id in ["ses_leave_stop", "ses_leave_arch"] {
            let mut record = test_session_record();
            record.session_id = id.into();
            record.status = SessionStatus::Idle;
            record.active_run_id = None;
            record.active_transcript_path = None;
            record.active_pid = None;
            record.worker_pid = None;
            record.transcripts_dir = global.join("sessions").join(id).join("transcripts");
            record.last_transcript_path = None;
            record.runs = Vec::new();
            write_session(&global, SessionScope::Active, &record).unwrap();
            let space = session_dir(&global, SessionScope::Active, id).join("messages");
            rupu_fleet::Bus::open(&space, "heron")
                .staying()
                .join(rupu_fleet::Member {
                    agent: "issue-reader".into(),
                    run_id: format!("run_{id}"),
                    kind: "session_turn".into(),
                    ..Default::default()
                })
                .unwrap();
        }

        stop_session_in_place(&global, "ses_leave_stop").unwrap();
        assert_eq!(
            left("ses_leave_stop", SessionScope::Active),
            [("heron".to_string(), false, "stopped".to_string())]
        );

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        let archived = archive("ses_leave_arch").await;
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        archived.unwrap();
        assert_eq!(
            left("ses_leave_arch", SessionScope::Archived),
            [("heron".to_string(), false, "archived".to_string())]
        );
    }

    /// A message delivered into a turn that failed before any model call saw
    /// it is seen by the next turn's first call, which writes its receipt,
    /// even when that turn seeds inline (a compaction dropped the seed
    /// reference in between).
    #[tokio::test]
    async fn a_message_a_failed_turn_never_showed_the_model_is_receipted_by_the_next() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let mut record = test_session_record();
        record.session_id = "ses_unseen01".into();
        record.workspace_path = workspace;
        record.project_root = None;
        record.repo_ref = None;
        record.issue_ref = None;
        record.target = None;
        record.workspace_strategy = None;
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        record.message_history = Vec::new();
        record.history_source_transcript = None;
        record.last_run_id = None;
        record.last_transcript_path = None;
        record.runs = Vec::new();
        record.total_turns = 0;
        write_session(&global, SessionScope::Active, &record).unwrap();
        let space = session_dir(&global, SessionScope::Active, &record.session_id).join("messages");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        let turn = |run_id: &str, script: &str| {
            std::env::set_var("RUPU_MOCK_PROVIDER_SCRIPT", script);
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: run_id.into(),
                prompt: format!("prompt for {run_id}"),
                operator_skills: Vec::new(),
            })
        };
        let ack = r#"[{ "AssistantText": { "text": "ack", "stop": "end_turn" } }]"#;
        turn("run_unseen_1", ack).await.expect("turn 1");
        let sent = rupu_fleet::Bus::open(&space, rupu_fleet::address::OPERATOR)
            .operator_send(rupu_fleet::OperatorMessage {
                expected_run_id: None,
                to: rupu_fleet::Address::Broadcast,
                body: "mind the auth module".into(),
                urgent: false,
                via: rupu_fleet::OperatorVia::Cli,
                viewer: None,
                client: None,
            })
            .unwrap();
        assert_eq!(sent.delivery().undelivered, [], "the agent is joined");
        turn("run_unseen_2", r#"[{ "ProviderError": "boom" }]"#)
            .await
            .expect("turn 2 is recorded as failed");
        let (mut after2, _) = read_session(&global, &record.session_id).unwrap();
        assert_eq!(after2.status, SessionStatus::Failed);
        let turn3_first_call = after2.total_turns;
        // What a compaction does to the seed reference.
        after2.history_source_transcript = None;
        write_session(&global, SessionScope::Active, &after2).unwrap();
        let turn3 = turn("run_unseen_3", ack).await;

        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        turn3.expect("turn 3");

        let seen: Vec<(String, u32)> = rupu_fleet::Bus::open(&space, rupu_fleet::address::OPERATOR)
            .read_log(None, usize::MAX)
            .unwrap()
            .lines
            .into_iter()
            .filter_map(|l| match l {
                rupu_fleet::LogLine::Seen { id, turn, .. } if id == sent.id() => Some((id, turn)),
                _ => None,
            })
            .collect();
        assert_eq!(
            seen,
            [(sent.id().to_string(), turn3_first_call)],
            "seen once, on turn 3's first call"
        );
    }

    /// A turn that failed before it loaded the session's history hands back
    /// no conversation: the session's history is left as the last good turn
    /// left it.
    #[test]
    fn a_turn_that_failed_during_setup_leaves_the_history_alone() {
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let earlier = tmp.path().join("earlier.jsonl");
        let mut session = test_session_record();
        session.message_history = vec![Message::user("first"), Message::assistant("ack")];
        session.history_source_transcript = Some(earlier.clone());

        let empty = tmp.path().join("empty.jsonl");
        std::fs::write(&empty, "").expect("write empty transcript");
        keep_failed_turn_history(&mut session, &empty, Vec::new());

        assert_eq!(session.message_history.len(), 2);
        assert_eq!(session.history_source_transcript, Some(earlier));
    }

    /// A failed turn whose transcript does not replay to its conversation
    /// still keeps the conversation (its prompt); only the seed reference is
    /// dropped, so the next turn seeds inline.
    #[test]
    fn a_failed_turn_that_does_not_replay_keeps_its_prompt_and_seeds_inline() {
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let mut session = test_session_record();
        session.message_history = vec![Message::user("first"), Message::assistant("ack")];
        session.history_source_transcript = Some(tmp.path().join("earlier.jsonl"));

        let empty = tmp.path().join("empty.jsonl");
        std::fs::write(&empty, "").expect("write empty transcript");
        let failed = vec![
            Message::user("first"),
            Message::assistant("ack"),
            Message::user("second"),
        ];
        keep_failed_turn_history(&mut session, &empty, failed.clone());

        assert_eq!(
            serde_json::to_value(&session.message_history).unwrap(),
            serde_json::to_value(&failed).unwrap()
        );
        assert_eq!(session.history_source_transcript, None);
    }

    /// A turn refused with no fallback chain ends `Failed`; its prompt stays
    /// in `message_history` and `last_error` is the outcome's own words, not
    /// "turn ended with status error".
    #[tokio::test]
    async fn a_refused_turn_keeps_its_prompt_and_names_the_refusal() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).expect("create global dir");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace dir");

        let mut record = test_session_record();
        record.session_id = "ses_refused01".into();
        record.workspace_path = workspace;
        record.project_root = None;
        record.repo_ref = None;
        record.issue_ref = None;
        record.target = None;
        record.workspace_strategy = None;
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        record.message_history = Vec::new();
        record.history_source_transcript = None;
        record.active_run_id = None;
        record.active_transcript_path = None;
        record.active_pid = None;
        record.worker_pid = None;
        record.last_run_id = None;
        record.last_transcript_path = None;
        // The entry `session send` records before the worker runs the turn.
        record.runs = vec![SessionRunRecord {
            managed_ownership_recorded: false,
            managed_owner: None,
            run_id: "run_refused_1".into(),
            prompt: "do the thing".into(),
            transcript_path: record.transcripts_dir.join("run_refused_1.jsonl"),
            started_at: Utc::now(),
            completed_at: None,
            status: None,
            total_tokens_in: 0,
            total_tokens_out: 0,
            total_tokens_cached: 0,
            duration_ms: 0,
            pid: None,
            error: None,
        }];
        record.total_turns = 0;
        write_session(&global, SessionScope::Active, &record).expect("write session");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "Reply": {
                "content": [{ "type": "text", "text": "I won't do that." }],
                "stop": { "reason": "refusal", "wire": { "provider": "anthropic", "value": "refusal" } }
            } }]"#,
        );
        let turn = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_refused_1".into(),
            prompt: "do the thing".into(),
            operator_skills: Vec::new(),
        })
        .await;
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        turn.expect("a refused turn is recorded, not propagated");

        let (after, _) = read_session(&global, &record.session_id).expect("read session");
        assert_eq!(after.status, SessionStatus::Failed, "{after:?}");
        assert_eq!(
            serde_json::to_value(&after.message_history).unwrap(),
            serde_json::to_value(vec![Message::user("do the thing")]).unwrap(),
            "the refused reply is discarded; the prompt survives"
        );
        let last_error = after.last_error.clone().unwrap_or_default();
        assert!(last_error.starts_with("refused"), "{last_error}");
        // A session's rung 3 is the next message, not a `rupu run`.
        assert!(!last_error.contains("rupu run"), "{last_error}");
        assert!(last_error.contains("send another message"), "{last_error}");
        let run = after
            .runs
            .iter()
            .find(|r| r.run_id == "run_refused_1")
            .expect("the turn's run entry");
        assert_eq!(run.status, Some(RunStatus::Error));
        assert_eq!(run.error.as_deref(), Some(last_error.as_str()));
    }

    fn usage_event(input: u32, output: u32, purpose: Option<&str>) -> TranscriptEvent {
        TranscriptEvent::Usage {
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            served_model: None,
            input_tokens: input,
            output_tokens: output,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: purpose.map(str::to_string),
        }
    }

    fn write_events(path: &Path, events: &[TranscriptEvent]) {
        let mut writer = JsonlWriter::create(path).expect("create transcript");
        for event in events {
            writer.write(event).expect("write event");
        }
        writer.flush().expect("flush transcript");
    }

    fn read_events(path: &Path) -> Vec<TranscriptEvent> {
        JsonlReader::iter(path)
            .expect("open transcript")
            .filter_map(Result::ok)
            .collect()
    }

    /// The `Usage` events a compaction summariser call left in `path`.
    fn compaction_usage(path: &Path) -> Vec<(u32, u32, String, String)> {
        read_events(path)
            .into_iter()
            .filter_map(|e| match e {
                TranscriptEvent::Usage {
                    provider,
                    model,
                    input_tokens,
                    output_tokens,
                    purpose: Some(p),
                    ..
                } if p == "compaction" => Some((input_tokens, output_tokens, provider, model)),
                _ => None,
            })
            .collect()
    }

    include!("session_orchestration_tests.rs");

    #[tokio::test]
    async fn named_account_effort_revalidates_each_actual_turn_against_recorded_scope() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let (global, mut record) = idle_dense_session(&tmp, "ses_account_effort");
        record.message_history.clear();
        let project = record.workspace_path.clone();
        record.project_root = Some(project.clone());
        record.launch_dir = Some(project.clone());
        fs::create_dir_all(project.join(".rupu")).unwrap();
        fs::write(
            global.join("config.toml"),
            "[providers.review]\nkind = 'anthropic'\n",
        )
        .unwrap();
        let project_config = project.join(".rupu/config.toml");
        fs::write(&project_config, "[providers.review]\nkind = 'openai'\n").unwrap();
        write_session(&global, SessionScope::Active, &record).unwrap();
        let cfg_paths = paths::config_paths(&global, Some(&project), &project).unwrap();
        let config = rupu_config::layer_files_locked(cfg_paths.layers()).unwrap();
        rupu_runtime::session_settings::SessionSettings {
            provider: Some("review".into()),
            model: Some("gpt-6.1-sol".into()),
            effort: Some("high".into()),
            tools: Some(vec![]),
            ..Default::default()
        }
        .save_with_config(
            &session_dir(&global, SessionScope::Active, &record.session_id),
            &config,
        )
        .unwrap();
        with_mock_home(
            &global,
            r#"[{ "AssistantText": { "text": "Local fixture reply.", "stop": "end_turn" } }]"#,
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: "run_account_effort".into(),
                prompt: "Local test".into(),
                operator_skills: vec![],
            }),
        )
        .await
        .unwrap();
        let events = read_events(&record.transcripts_dir.join("run_account_effort.jsonl"));
        assert!(events.iter().any(|e| matches!(e, TranscriptEvent::RunStart { provider, model, .. } if provider == "review" && model == "gpt-6.1-sol")));
        let saved = rupu_runtime::session_settings::SessionSettings::read(&session_dir(
            &global,
            SessionScope::Active,
            &record.session_id,
        ))
        .unwrap();
        assert_eq!(saved.provider.as_deref(), Some("review"));
        assert_eq!(saved.effort.as_deref(), Some("high"));
        // A later configuration change must not reuse the earlier kind assumption.
        fs::write(&project_config, "[providers.review]\nkind = 'anthropic'\n").unwrap();
        let error = with_mock_home(
            &global,
            "[]",
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: "run_account_changed".into(),
                prompt: "Must not dispatch".into(),
                operator_skills: vec![],
            }),
        )
        .await
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("reasoning effort is unsupported"));
        assert!(!record
            .transcripts_dir
            .join("run_account_changed.jsonl")
            .exists());
    }

    #[tokio::test]
    async fn session_settings_reach_the_turn_without_rewriting_defaults_or_limits() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let (global, mut record) = idle_dense_session(&tmp, "ses_settings_turn");
        record.message_history.clear();
        record.agent_system_prompt = "CAPABILITIES_SYSTEM_PRIVATE_FIXTURE".into();
        record.model_limits = Some(rupu_providers::model_limits::ModelLimits::fixed(
            123_456, 7_890,
        ));
        write_session(&global, SessionScope::Active, &record).unwrap();
        let saved_settings = rupu_runtime::session_settings::SessionSettings {
            provider: Some("openai".into()),
            model: Some("session-override-model".into()),
            tools: Some(vec!["agents.list".into()]),
            ..Default::default()
        }
        .save(&session_dir(
            &global,
            SessionScope::Active,
            &record.session_id,
        ))
        .unwrap();
        let saved_orchestration =
            rupu_runtime::session_orchestration::SessionOrchestration::default()
                .save(&session_dir(
                    &global,
                    SessionScope::Active,
                    &record.session_id,
                ))
                .unwrap();
        let request_id = "req_settings";
        enqueue_session_turn_request(
            &global,
            SessionScope::Active,
            &record.session_id,
            SessionTurnRequest {
                project_notes: None,
                managed_ownership_recorded: false,
                managed_owner: None,
                version: 1,
                request_id: request_id.into(),
                run_id: "run_settings".into(),
                prompt: "CAPABILITIES_MESSAGE_PRIVATE_FIXTURE".into(),
                transcript_path: record.transcripts_dir.join("run_settings.jsonl"),
                enqueued_at: Utc::now(),
                compact: false,
                operator_skills: Vec::new(),
            },
        )
        .unwrap();
        let queued: serde_json::Value = serde_json::from_slice(
            &std::fs::read(session_turn_request_path(
                &global,
                SessionScope::Active,
                &record.session_id,
                request_id,
            ))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            queued["version"], 4,
            "older workers must refuse turns with settings and orchestration revisions"
        );
        with_mock_home(
            &global,
            r#"[{ "AssistantText": { "text": "CAPABILITIES_ASSISTANT_PRIVATE_FIXTURE", "stop": "end_turn" } }]"#,
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: "run_settings".into(),
                prompt: "CAPABILITIES_MESSAGE_PRIVATE_FIXTURE".into(),
                operator_skills: Vec::new(),
            }),
        )
        .await
        .unwrap();
        let events: Vec<_> = JsonlReader::iter(record.transcripts_dir.join("run_settings.jsonl"))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(events.iter().any(|e| matches!(e, TranscriptEvent::RunStart { provider, model, .. } if model == "session-override-model" && provider == "openai")));
        let grants = events
            .iter()
            .find_map(|event| match event {
                TranscriptEvent::ToolGrant { entries, .. } => Some(entries),
                _ => None,
            })
            .expect("effective tool grant recorded");
        assert!(grants.iter().any(|entry| entry.tool == "agents.list"));
        assert!(!grants.iter().any(|entry| entry.tool == "read_file"));
        // The persisted evidence must describe this assembled turn's exact
        // offered grant and revisions without copying its private conversation.
        let snapshot_text = fs::read_to_string(
            session_dir(&global, SessionScope::Active, &record.session_id)
                .join("capabilities.json"),
        )
        .unwrap();
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot_text).unwrap();
        let effective: rupu_runtime::session_readiness::RunReadiness =
            serde_json::from_value(snapshot["effective"].clone()).unwrap();
        assert_eq!(snapshot["schema_version"], 1);
        assert_eq!(snapshot["session_id"], record.session_id);
        assert_eq!(snapshot["workspace_id"], record.workspace_id);
        assert_eq!(snapshot["settings_revision"], saved_settings.revision);
        assert_eq!(
            snapshot["orchestration_revision"],
            saved_orchestration.revision
        );
        assert_eq!(effective.run_id, "run_settings");
        assert_eq!(effective.applies, "assembled_turn");
        assert_eq!(
            effective
                .tools
                .iter()
                .filter(|tool| tool.offered)
                .map(|tool| tool.name.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            grants
                .iter()
                .map(|entry| entry.tool.as_str())
                .collect::<std::collections::BTreeSet<_>>()
        );
        let transcript_text = serde_json::to_string(&events).unwrap();
        for secret in [
            "CAPABILITIES_SYSTEM_PRIVATE_FIXTURE",
            "CAPABILITIES_MESSAGE_PRIVATE_FIXTURE",
            "CAPABILITIES_ASSISTANT_PRIVATE_FIXTURE",
        ] {
            assert!(
                transcript_text.contains(secret),
                "fixture must reach the actual turn"
            );
            assert!(
                !snapshot_text.contains(secret),
                "capabilities leaked conversation text"
            );
        }
        let after = read_session(&global, &record.session_id).unwrap().0;
        assert_eq!(after.model, record.model);
        assert_eq!(after.provider_name, record.provider_name);
        assert_eq!(after.model_limits.unwrap().input.tokens, Some(123_456));
        assert!(!after.message_history.is_empty());
    }

    #[tokio::test]
    async fn session_settings_compaction_uses_explicit_window_and_selected_provider() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let (global, mut record) = idle_dense_session(&tmp, "ses_settings_compact");
        record.model_limits = Some(rupu_providers::model_limits::ModelLimits::fixed(
            200_000, 900,
        ));
        let last = record.transcripts_dir.join("run_previous.jsonl");
        fs::write(&last, b"").unwrap();
        record.last_transcript_path = Some(last.clone());
        write_session(&global, SessionScope::Active, &record).unwrap();
        rupu_runtime::session_settings::SessionSettings {
            provider: Some("openai".into()),
            model: Some("compact-override-model".into()),
            ..Default::default()
        }
        .save(&session_dir(
            &global,
            SessionScope::Active,
            &record.session_id,
        ))
        .unwrap();

        assert_eq!(
            settings_compaction_threshold(&record, false, Some(1000)),
            Some(100)
        );
        assert_eq!(
            settings_compaction_threshold(&record, true, Some(1000)),
            Some(800)
        );
        assert_eq!(settings_compaction_threshold(&record, true, None), None);
        let before = fs::read(session_record_path(
            &global,
            SessionScope::Active,
            &record.session_id,
        ))
        .unwrap();
        let error = compact_recorded(&global, SessionScope::Active, &record.session_id, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("explicit context window"));
        let request = SessionTurnRequest {
            project_notes: None,
            managed_ownership_recorded: false,
            managed_owner: None,
            version: 3,
            request_id: "req_compact_settings".into(),
            run_id: "run_compact_settings".into(),
            prompt: "[compact]".into(),
            transcript_path: record.transcripts_dir.join("run_compact_settings.jsonl"),
            enqueued_at: Utc::now(),
            compact: true,
            operator_skills: Vec::new(),
        };
        let error =
            run_compact_request(&global, SessionScope::Active, &record.session_id, &request)
                .await
                .unwrap_err();
        assert!(error.to_string().contains("--window"));
        assert_eq!(
            fs::read(session_record_path(
                &global,
                SessionScope::Active,
                &record.session_id
            ))
            .unwrap(),
            before
        );
        assert!(!request.transcript_path.exists());

        with_mock_home(
            &global,
            SUMMARY_SCRIPT,
            compact(&record.session_id, Some(8_000), None),
        )
        .await
        .unwrap();
        assert_eq!(
            compaction_usage(&last),
            vec![(500, 10, "openai".into(), "compact-override-model".into())]
        );
        let after = read_session(&global, &record.session_id).unwrap().0;
        assert!(after.message_history.len() < record.message_history.len());
        assert_eq!(after.model, record.model);
        assert_eq!(after.model_limits.unwrap().output.tokens, Some(900));
    }

    /// An idle session under `<tmp>/global` with a dense history (~6k
    /// tokens). Compaction tests summarise it under an 8,000-token window:
    /// small enough for one capped summariser pass, which a 1,000-token
    /// window can't give (the summariser's own prompt and the task alone
    /// exceed it). The recipe is that of
    /// `compact_clears_history_source_transcript_and_next_turn_seeds_inline`).
    pub(super) fn idle_dense_session(
        tmp: &tempfile::TempDir,
        session_id: &str,
    ) -> (PathBuf, SessionRecord) {
        let global = tmp.path().join("global");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace dir");
        let mut record = test_session_record();
        record.session_id = session_id.into();
        record.status = SessionStatus::Idle;
        record.workspace_path = workspace;
        record.project_root = None;
        record.repo_ref = None;
        record.issue_ref = None;
        record.target = None;
        record.workspace_strategy = None;
        record.transcripts_dir = global.join("sessions").join(session_id).join("transcripts");
        std::fs::create_dir_all(&record.transcripts_dir).expect("create transcripts dir");
        let dense_chunk = "x".repeat(1000);
        let mut history = vec![Message::user(&format!("task: {dense_chunk}"))];
        for i in 0..5 {
            history.push(Message::assistant(&format!("assistant {i}: {dense_chunk}")));
            history.push(Message::user(&format!("user {i}: {dense_chunk}")));
        }
        record.message_history = history;
        record.compact_at_percent = Some(80);
        record.context_window_tokens = None;
        record.active_run_id = None;
        record.active_transcript_path = None;
        record.active_pid = None;
        record.worker_pid = None;
        record.last_run_id = None;
        record.last_transcript_path = None;
        record.runs = Vec::new();
        record.total_tokens_cached = 0;
        (global, record)
    }

    /// Run `f` with `RUPU_HOME` = `global` and the mock provider scripted
    /// to `script`, restoring both afterwards.
    pub(super) async fn with_mock_home<T>(
        global: &Path,
        script: &str,
        f: impl std::future::Future<Output = T>,
    ) -> T {
        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", global);
        std::env::set_var("RUPU_MOCK_PROVIDER_SCRIPT", script);
        let out = f.await;
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        out
    }

    const SUMMARY_SCRIPT: &str = r#"[{ "AssistantText": { "text": "Summary of prior work.", "stop": "end_turn", "input_tokens": 500, "output_tokens": 10 } }]"#;

    /// A summariser that refuses: billed, but its answer is rejected.
    const REFUSED_SUMMARY_SCRIPT: &str = r#"[{ "AssistantText": { "text": "I cannot help.", "stop": "refusal", "input_tokens": 500, "output_tokens": 10 } }]"#;

    /// Ruling (Task 3 review): the compaction summariser's `Usage` event
    /// carries the WHOLE history as input — calibrating the next manual
    /// `session compact` against it would size the recent budget wrong.
    #[test]
    fn last_turn_input_tokens_ignores_compaction_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("run_turn.jsonl");
        write_events(
            &path,
            &[
                usage_event(1_200, 40, None),
                usage_event(95_000, 800, Some("compaction")),
            ],
        );
        assert_eq!(last_turn_input_tokens(&path), Some(1_200));
    }

    /// A session-compaction summariser call records the prompt-cache writes
    /// it was billed for, like the agent runner's in-run compaction.
    #[test]
    fn compaction_usage_event_carries_cache_write_tokens() {
        let usage = rupu_providers::types::Usage {
            input_tokens: 900,
            output_tokens: 10,
            cached_tokens: 200,
            cache_write_tokens: 40,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            reasoning_tokens: 2,
        };
        match compaction_usage_event("anthropic", "claude-x", &usage) {
            TranscriptEvent::Usage {
                cached_tokens,
                cache_write_tokens,
                output_tokens,
                ..
            } => {
                assert_eq!(cached_tokens, 200);
                assert_eq!(cache_write_tokens, 40);
                assert_eq!(output_tokens, 12);
            }
            other => panic!("expected a usage event, got {other:?}"),
        }
    }

    /// Ruling (Task 3 review): the TUI context gauge tracks the last TURN's
    /// prompt size; a compaction call is billed spend but not a turn.
    #[test]
    fn tui_context_gauge_ignores_compaction_usage() {
        let mut state = SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        );
        state.push_transcript_event(&usage_event(1_200, 40, None));
        state.push_transcript_event(&usage_event(95_000, 800, Some("compaction")));
        assert_eq!(state.last_turn_input_tokens, 1_200);
        // ... while the spend still counts toward the session's usage.
        assert_eq!(state.live_usage.input_tokens, 96_200);
        assert_eq!(state.live_usage.output_tokens, 840);
    }

    /// Ruling (Task 3 review): the offline `rupu session compact` makes a
    /// billed summariser call; its spend lands as a `purpose: compaction`
    /// `Usage` event on the transcript it calibrated from (the session's
    /// latest turn), so every usage fold over the session's transcripts
    /// sees it.
    #[tokio::test]
    async fn manual_compact_records_the_summariser_spend_on_the_sessions_transcript() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_compact_spend01");
        let last = record.transcripts_dir.join("run_prev.jsonl");
        write_events(
            &last,
            &[
                TranscriptEvent::RunStart {
                    codename: None,
                    run_id: "run_prev".into(),
                    workspace_id: "ws_test".into(),
                    agent: "issue-reader".into(),
                    provider: "anthropic".into(),
                    model: "claude-sonnet-4-6".into(),
                    started_at: Utc::now(),
                    mode: RunMode::Bypass,
                    schema: None,
                    system_prompt: None,
                    customer: None,
                    launch_skills: Vec::new(),
                    launch_preload_skills: Vec::new(),
                    launch_args: Vec::new(),
                },
                usage_event(6_000, 50, None),
                TranscriptEvent::RunComplete {
                    run_id: "run_prev".into(),
                    status: RunStatus::Ok,
                    total_tokens: 6_050,
                    duration_ms: 10,
                    error: None,
                    outcome: None,
                },
            ],
        );
        record.last_run_id = Some("run_prev".into());
        record.last_transcript_path = Some(last.clone());
        write_session(&global, SessionScope::Active, &record).expect("write session");

        with_mock_home(
            &global,
            SUMMARY_SCRIPT,
            compact(&record.session_id, Some(8_000), None),
        )
        .await
        .expect("compact completes");

        assert_eq!(
            compaction_usage(&last),
            vec![(500, 10, "anthropic".into(), "claude-sonnet-4-6".into())]
        );
        // The appended event never mis-calibrates the next compaction.
        assert_eq!(last_turn_input_tokens(&last), Some(6_000));
    }

    /// A rejected (refused) summary was still billed: the offline compact
    /// records its spend like a successful one's, leaves the history alone,
    /// and fails with the rejection reason.
    #[tokio::test]
    async fn manual_compact_records_the_spend_of_a_rejected_summary() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_compact_reject1");
        let last = record.transcripts_dir.join("run_prev.jsonl");
        write_events(
            &last,
            &[
                TranscriptEvent::RunStart {
                    codename: None,
                    run_id: "run_prev".into(),
                    workspace_id: "ws_test".into(),
                    agent: "issue-reader".into(),
                    provider: "anthropic".into(),
                    model: "claude-sonnet-4-6".into(),
                    started_at: Utc::now(),
                    mode: RunMode::Bypass,
                    schema: None,
                    system_prompt: None,
                    customer: None,
                    launch_skills: Vec::new(),
                    launch_preload_skills: Vec::new(),
                    launch_args: Vec::new(),
                },
                usage_event(6_000, 50, None),
                TranscriptEvent::RunComplete {
                    run_id: "run_prev".into(),
                    status: RunStatus::Ok,
                    total_tokens: 6_050,
                    duration_ms: 10,
                    error: None,
                    outcome: None,
                },
            ],
        );
        record.last_run_id = Some("run_prev".into());
        record.last_transcript_path = Some(last.clone());
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let history_len = record.message_history.len();

        let err = with_mock_home(
            &global,
            REFUSED_SUMMARY_SCRIPT,
            compact(&record.session_id, Some(8_000), None),
        )
        .await
        .expect_err("a refused summary fails the compaction");
        assert!(
            err.to_string()
                .contains("compaction summary rejected: refused"),
            "got: {err}"
        );

        assert_eq!(
            compaction_usage(&last),
            vec![(500, 10, "anthropic".into(), "claude-sonnet-4-6".into())]
        );
        let (after, _) = read_session(&global, &record.session_id).expect("read session");
        assert_eq!(
            after.message_history.len(),
            history_len,
            "history untouched"
        );
    }

    /// A compaction whose session changed under it writes nothing: the
    /// record a turn (or a stop) wrote meanwhile stays.
    #[test]
    fn a_compaction_commit_over_a_changed_record_is_discarded() {
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, record) = idle_dense_session(&tmp, "ses_compact_stale1");
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let path = session_record_path(&global, SessionScope::Active, &record.session_id);
        let read = fs::read(&path).unwrap();
        let mut compacted = record.clone();
        compacted.message_history.truncate(1);

        let mut turned = record.clone();
        turned.total_turns += 1;
        write_session(&global, SessionScope::Active, &turned).unwrap();
        let after_turn = fs::read(&path).unwrap();
        assert!(!commit_if_unchanged(&global, SessionScope::Active, &compacted, &read).unwrap());
        assert_eq!(
            fs::read(&path).unwrap(),
            after_turn,
            "the turn's record stays"
        );

        // Unchanged since it was read: written.
        assert!(
            commit_if_unchanged(&global, SessionScope::Active, &compacted, &after_turn).unwrap()
        );
        let (now, _) = read_session(&global, &record.session_id).unwrap();
        assert_eq!(now.message_history.len(), 1);
    }

    /// While a live compaction holds the session, every command that would
    /// write it refuses, and another compaction too; once its process is
    /// gone the marker is stale and nothing is refused.
    #[tokio::test]
    async fn a_live_compaction_refuses_writers_and_a_stale_one_does_not() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, record) = idle_dense_session(&tmp, "ses_compact_busy01");
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let dir = session_dir(&global, SessionScope::Active, &record.session_id);
        compaction::begin(
            &dir,
            "cmp_other",
            std::process::id(),
            rupu_launch::proc::own_start_stamp(),
            rupu_launch::proc::process_alive,
        )
        .unwrap();
        let busy = |r: anyhow::Result<()>| {
            let e = r.expect_err("refused while compacting").to_string();
            assert!(e.contains("is being compacted"), "{e}");
        };
        busy(stop_session_in_place(&global, &record.session_id));
        busy(ensure_not_compacting(
            &global,
            SessionScope::Active,
            &record.session_id,
        ));
        busy(
            with_mock_home(
                &global,
                SUMMARY_SCRIPT,
                compact(&record.session_id, Some(1000), None),
            )
            .await,
        );
        let (unchanged, _) = read_session(&global, &record.session_id).unwrap();
        assert_eq!(unchanged.status, record.status);

        // A marker whose process is gone: `pid` 0 is never alive.
        compaction::end(&dir, "cmp_other", None).unwrap();
        compaction::begin(&dir, "cmp_dead", 0, None, |_, _| true).unwrap();
        ensure_not_compacting(&global, SessionScope::Active, &record.session_id)
            .expect("a stale marker refuses nothing");
        stop_session_in_place(&global, &record.session_id).expect("stop goes through");
    }

    /// The compaction records how it ended and clears its marker.
    #[tokio::test]
    async fn a_compaction_records_its_outcome_and_clears_its_marker() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, record) = idle_dense_session(&tmp, "ses_compact_done01");
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let dir = session_dir(&global, SessionScope::Active, &record.session_id);
        with_mock_home(
            &global,
            SUMMARY_SCRIPT,
            compact(&record.session_id, Some(8_000), Some("cmp_given".into())),
        )
        .await
        .expect("compact completes");
        assert_eq!(compaction::live(&dir, |_, _| true).unwrap(), None);
        let r = compaction::last_result(&dir).expect("a result");
        assert_eq!(r.id, "cmp_given");
        assert_eq!(r.outcome, compaction::Outcome::Compacted, "{r:?}");
    }

    /// Same for the worker's compact pseudo-run: the rejected summary's spend
    /// lands in its own transcript, and the run ends in error with the reason.
    #[tokio::test]
    async fn compact_pseudo_run_records_the_spend_of_a_rejected_summary() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_compact_reject2");
        record.context_window_tokens = Some(8_000);
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let request = SessionTurnRequest {
            project_notes: None,
            managed_ownership_recorded: false,
            managed_owner: None,
            version: SessionTurnRequest::VERSION,
            request_id: "req_1".into(),
            run_id: "run_compact02".into(),
            prompt: "[compact]".into(),
            transcript_path: record.transcripts_dir.join("run_compact02.jsonl"),
            enqueued_at: Utc::now(),
            compact: true,
            operator_skills: Vec::new(),
        };

        with_mock_home(
            &global,
            REFUSED_SUMMARY_SCRIPT,
            run_compact_request(&global, SessionScope::Active, &record.session_id, &request),
        )
        .await
        .expect("the pseudo-run finishes even though the summary is rejected");

        assert_eq!(
            compaction_usage(&request.transcript_path),
            vec![(500, 10, "anthropic".into(), "claude-sonnet-4-6".into())]
        );
        let failed = JsonlReader::iter(&request.transcript_path)
            .expect("open transcript")
            .filter_map(Result::ok)
            .any(|e| match e {
                TranscriptEvent::RunComplete { status, error, .. } => {
                    status == RunStatus::Error
                        && error
                            .as_deref()
                            .is_some_and(|m| m.contains("compaction summary rejected: refused"))
                }
                _ => false,
            });
        assert!(failed, "RunComplete carries the rejection reason");
    }

    /// Ruling (Task 3 review): the worker's compact pseudo-run writes its
    /// summariser spend into its own transcript.
    #[tokio::test]
    async fn compact_pseudo_run_records_the_summariser_spend_in_its_transcript() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_compact_spend02");
        record.context_window_tokens = Some(8_000);
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let request = SessionTurnRequest {
            project_notes: None,
            managed_ownership_recorded: false,
            managed_owner: None,
            version: SessionTurnRequest::VERSION,
            request_id: "req_1".into(),
            run_id: "run_compact01".into(),
            prompt: "[compact]".into(),
            transcript_path: record.transcripts_dir.join("run_compact01.jsonl"),
            enqueued_at: Utc::now(),
            compact: true,
            operator_skills: Vec::new(),
        };

        with_mock_home(
            &global,
            SUMMARY_SCRIPT,
            run_compact_request(&global, SessionScope::Active, &record.session_id, &request),
        )
        .await
        .expect("compact pseudo-run completes");

        assert_eq!(
            compaction_usage(&request.transcript_path),
            vec![(500, 10, "anthropic".into(), "claude-sonnet-4-6".into())]
        );
    }

    /// A compaction request persists its customer on the session record
    /// BEFORE it runs (as a turn does), so one that fails early still leaves
    /// the record showing the customer it resolved.
    #[tokio::test]
    async fn a_compaction_that_fails_early_still_records_its_customer() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_compact_customer01");
        let store = rupu_workspace::CustomerStore::new(&global);
        store
            .create(
                "acme",
                &rupu_workspace::NewCustomer {
                    name: "Acme".into(),
                    ..Default::default()
                },
            )
            .expect("create customer");
        store
            .assign(
                "acme",
                rupu_workspace::ProjectRef::Path(&record.workspace_path),
            )
            .expect("assign");
        record.customer = Some(None);
        record.provider_name = "no-such-provider".into();
        record.context_window_tokens = Some(1000);
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let request = SessionTurnRequest {
            project_notes: None,
            managed_ownership_recorded: false,
            managed_owner: None,
            version: SessionTurnRequest::VERSION,
            request_id: "req_1".into(),
            run_id: "run_compact_customer".into(),
            prompt: "[compact]".into(),
            transcript_path: record.transcripts_dir.join("run_compact_customer.jsonl"),
            enqueued_at: Utc::now(),
            compact: true,
            operator_skills: Vec::new(),
        };
        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        let result =
            run_compact_request(&global, SessionScope::Active, &record.session_id, &request).await;
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }
        assert!(result.is_err(), "the provider can't be built");
        let after = read_session(&global, &record.session_id).expect("read").0;
        assert_eq!(after.customer, Some(Some("acme".to_string())));
    }

    /// The run-start `model_limits` notice message from a turn's transcript.
    fn model_limits_notice(transcript: &Path) -> String {
        let notices: Vec<String> = JsonlReader::iter(transcript)
            .expect("open turn transcript")
            .filter_map(Result::ok)
            .filter_map(|e| match e {
                TranscriptEvent::Notice { kind, message } if kind == "model_limits" => {
                    Some(message)
                }
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "exactly one model_limits notice per run");
        notices.into_iter().next().unwrap()
    }

    /// Spec 2026-09-30 §6.5: limits stored on the session record are REUSED by
    /// later turns, never re-resolved mid-session. The stored value
    /// (`fixed(123_456, 7_890)`, no pins) must reach the turn's run — visible in
    /// its `model_limits` notice — even though re-resolving against the mock
    /// provider would yield "input unknown … exposes no model limits". The
    /// control session (no stored limits) proves the assertion discriminates:
    /// it resolves on its first turn and persists the result.
    #[tokio::test]
    async fn stored_session_limits_are_reused_not_re_resolved() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");

        let (global, mut stored) = idle_dense_session(&tmp, "ses_limits_reuse1");
        let (_, mut control) = idle_dense_session(&tmp, "ses_limits_ctrl01");
        for r in [&mut stored, &mut control] {
            // No agent pins: only the stored/resolved limits can speak.
            r.message_history = Vec::new();
            r.compact_at_percent = None;
            r.context_window_tokens = None;
            r.max_tokens = None;
        }
        stored.model_limits = Some(rupu_providers::model_limits::ModelLimits::fixed(
            123_456, 7_890,
        ));
        control.model_limits = None;
        write_session(&global, SessionScope::Active, &stored).expect("write stored session");
        write_session(&global, SessionScope::Active, &control).expect("write control session");

        for (rec, run_id) in [(&stored, "run_limits_reuse"), (&control, "run_limits_ctrl")] {
            with_mock_home(
                &global,
                r#"[{ "AssistantText": { "text": "ok", "stop": "end_turn" } }]"#,
                run_turn(RunTurnArgs {
                    project_notes: None,
                    session_id: rec.session_id.clone(),
                    run_id: run_id.into(),
                    prompt: "go".into(),
                    operator_skills: Vec::new(),
                }),
            )
            .await
            .expect("turn completes");
        }

        let stored_notice =
            model_limits_notice(&stored.transcripts_dir.join("run_limits_reuse.jsonl"));
        assert!(
            stored_notice.contains("input 123,456 · output 7,890"),
            "the stored limits must be reused verbatim: {stored_notice}"
        );
        assert!(
            !stored_notice.contains("exposes no model limits"),
            "a stored session must not re-resolve against the provider: {stored_notice}"
        );
        let (after, _) = read_session(&global, &stored.session_id).expect("read stored");
        let kept = after.model_limits.expect("stored limits survive the turn");
        assert_eq!(kept.input.tokens, Some(123_456));
        assert_eq!(kept.output.tokens, Some(7_890));

        let control_notice =
            model_limits_notice(&control.transcripts_dir.join("run_limits_ctrl.jsonl"));
        assert!(
            control_notice.contains("input unknown")
                && control_notice.contains("exposes no model limits"),
            "a session with no stored limits resolves on its first turn: {control_notice}"
        );
        let (after, _) = read_session(&global, &control.session_id).expect("read control");
        assert!(
            after.model_limits.is_some(),
            "the first turn's resolution is persisted for later turns"
        );
    }

    /// Seed a fresh `anthropic` model-list cache (200K input / 64K output for
    /// the test session's model) under `global`'s cache dir.
    fn seed_fresh_anthropic_cache(global: &Path) {
        let dir = global.join("cache/models");
        std::fs::create_dir_all(&dir).expect("create cache dir");
        let body = format!(
            r#"{{"schema":2,"fetched_at":"{}","models":[{{"id":"claude-sonnet-4-6","context_window":200000,"max_output_tokens":64000}}]}}"#,
            Utc::now().to_rfc3339()
        );
        std::fs::write(dir.join("anthropic.json"), body).expect("write cache");
    }

    /// A transient first-turn failure (fetch timeout, network blip) stores
    /// all-`Unknown` limits. That must not lock the session to unknown for its
    /// whole life: the next turn re-resolves (a cache read unless stale) and
    /// persists what it finds. A stored value with ANY known side — notably
    /// one learned from an overflow — is still reused verbatim.
    #[tokio::test]
    async fn all_unknown_stored_limits_are_re_resolved_on_the_next_turn() {
        use rupu_providers::model_limits::{Limit, LimitSource, ModelLimits};
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");

        let (global, mut unknown) = idle_dense_session(&tmp, "ses_limits_unkn01");
        let (_, mut learned) = idle_dense_session(&tmp, "ses_limits_lrnd01");
        for r in [&mut unknown, &mut learned] {
            r.message_history = Vec::new();
            r.compact_at_percent = None;
            r.context_window_tokens = None;
            r.max_tokens = None;
        }
        unknown.model_limits = Some(ModelLimits::unknown());
        let mut partial = ModelLimits::unknown();
        partial.input = Limit::new(150_000, LimitSource::Observed);
        learned.model_limits = Some(partial);
        write_session(&global, SessionScope::Active, &unknown).expect("write unknown session");
        write_session(&global, SessionScope::Active, &learned).expect("write learned session");
        seed_fresh_anthropic_cache(&global);

        for (rec, run_id) in [(&unknown, "run_limits_unkn"), (&learned, "run_limits_lrnd")] {
            with_mock_home(
                &global,
                r#"[{ "AssistantText": { "text": "ok", "stop": "end_turn" } }]"#,
                run_turn(RunTurnArgs {
                    project_notes: None,
                    session_id: rec.session_id.clone(),
                    run_id: run_id.into(),
                    prompt: "go".into(),
                    operator_skills: Vec::new(),
                }),
            )
            .await
            .expect("turn completes");
        }

        let notice = model_limits_notice(&unknown.transcripts_dir.join("run_limits_unkn.jsonl"));
        assert!(
            notice.contains("input 200,000 · output 64,000"),
            "all-unknown stored limits must be re-resolved: {notice}"
        );
        let (after, _) = read_session(&global, &unknown.session_id).expect("read unknown");
        let l = after.model_limits.expect("limits persisted");
        assert_eq!(l.input.tokens, Some(200_000));
        assert_eq!(l.output.tokens, Some(64_000));

        let notice = model_limits_notice(&learned.transcripts_dir.join("run_limits_lrnd.jsonl"));
        assert!(
            notice.contains("input 150,000"),
            "a partially known stored value is reused, not re-resolved: {notice}"
        );
        let (after, _) = read_session(&global, &learned.session_id).expect("read learned");
        let l = after.model_limits.expect("limits kept");
        assert_eq!(l.input, Limit::new(150_000, LimitSource::Observed));
    }

    /// A note is about the resolution that produced it — often relative to
    /// that moment ("model list refresh failed 2m ago …"). Reused verbatim,
    /// every later turn's notice would repeat the stale "2m ago" for hours.
    /// Stored limits are persisted without their note, and a note on an older
    /// stored value is not repeated.
    #[tokio::test]
    async fn a_stored_note_is_not_repeated_by_later_turns() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_limits_note01");
        record.message_history = Vec::new();
        record.compact_at_percent = None;
        record.context_window_tokens = None;
        record.max_tokens = None;
        let mut stored = rupu_providers::model_limits::ModelLimits::fixed(123_456, 7_890);
        stored.note =
            Some("model list refresh failed 2m ago (connection refused); retrying after 5m".into());
        record.model_limits = Some(stored);
        write_session(&global, SessionScope::Active, &record).expect("write session");

        with_mock_home(
            &global,
            r#"[{ "AssistantText": { "text": "ok", "stop": "end_turn" } }]"#,
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: "run_limits_note".into(),
                prompt: "go".into(),
                operator_skills: Vec::new(),
            }),
        )
        .await
        .expect("turn completes");

        let notice = model_limits_notice(&record.transcripts_dir.join("run_limits_note.jsonl"));
        assert!(notice.contains("input 123,456"), "reused: {notice}");
        assert!(!notice.contains("2m ago"), "stale note repeated: {notice}");
        let (after, _) = read_session(&global, &record.session_id).expect("read session");
        assert_eq!(
            after.model_limits.expect("limits kept").note,
            None,
            "persisted without the note"
        );
    }

    /// An all-unknown stored value re-resolves on every turn (above). While
    /// the provider's model list is down that must not cost every turn the
    /// full fetch timeout: the re-resolve honours the refresh-failure marker
    /// like any launch, and says so in the notice.
    #[tokio::test]
    async fn re_resolving_an_unknown_session_honours_the_refresh_failure_marker() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_limits_neg01");
        record.message_history = Vec::new();
        record.compact_at_percent = None;
        record.context_window_tokens = None;
        record.max_tokens = None;
        record.model_limits = Some(rupu_providers::model_limits::ModelLimits::unknown());
        write_session(&global, SessionScope::Active, &record).expect("write session");
        let cache = global.join("cache/models");
        std::fs::create_dir_all(&cache).expect("create cache dir");
        std::fs::write(
            cache.join("anthropic.failed"),
            serde_json::json!({
                "failed_at": (Utc::now() - chrono::Duration::minutes(1)).to_rfc3339(),
                "error": "connection refused",
            })
            .to_string(),
        )
        .expect("write marker");

        with_mock_home(
            &global,
            r#"[{ "AssistantText": { "text": "ok", "stop": "end_turn" } }]"#,
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: "run_limits_neg".into(),
                prompt: "go".into(),
                operator_skills: Vec::new(),
            }),
        )
        .await
        .expect("turn completes");

        let notice = model_limits_notice(&record.transcripts_dir.join("run_limits_neg.jsonl"));
        assert!(
            notice.contains("model list refresh failed 1m ago (connection refused)")
                && notice.contains("retrying after 5m"),
            "the marker suppressed the refetch: {notice}"
        );
        assert!(
            !notice.contains("exposes no model limits"),
            "the provider was not asked: {notice}"
        );
    }

    /// A turn that learns a limit from an overflow and then FAILS must still
    /// persist it, or the next turn starts from the stale limit and overflows
    /// the same way again. A one-message history can be neither compacted nor
    /// trimmed, so the clamp here is followed by `ContextOverflow`.
    #[tokio::test]
    async fn a_failed_turn_still_persists_the_learned_limit() {
        use rupu_providers::model_limits::{Limit, LimitSource};
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_limits_fail01");
        record.message_history = Vec::new();
        record.compact_at_percent = None;
        record.context_window_tokens = Some(1_000_000);
        record.max_tokens = None;
        record.model_limits = None;
        write_session(&global, SessionScope::Active, &record).expect("write session");

        with_mock_home(
            &global,
            r#"[{ "ProviderError": "prompt is too long: 250000 tokens > 200000 maximum" }]"#,
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: "run_limits_fail".into(),
                prompt: "go".into(),
                operator_skills: Vec::new(),
            }),
        )
        .await
        .expect("a failed agent run is recorded, not propagated");

        let (after, _) = read_session(&global, &record.session_id).expect("read session");
        assert_eq!(after.status, SessionStatus::Failed, "{after:?}");
        let l = after
            .model_limits
            .expect("a failed turn still persists the run's limits");
        assert_eq!(l.input, Limit::new(200_000, LimitSource::Observed));
    }

    /// A turn's cached tokens come from its `RunResult` — the summed
    /// provider-reported figure — not the worker's streaming snapshot
    /// (which a non-streaming or snapshot-less provider never fills).
    #[tokio::test]
    async fn turn_records_cached_tokens_from_the_run_result() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let (global, mut record) = idle_dense_session(&tmp, "ses_cached01");
        record.message_history = Vec::new();
        record.runs = vec![SessionRunRecord {
            managed_ownership_recorded: false,
            managed_owner: None,
            run_id: "run_cached".into(),
            prompt: "go".into(),
            transcript_path: record.transcripts_dir.join("run_cached.jsonl"),
            started_at: Utc::now(),
            completed_at: None,
            status: None,
            total_tokens_in: 0,
            total_tokens_out: 0,
            total_tokens_cached: 0,
            duration_ms: 0,
            pid: None,
            error: None,
        }];
        write_session(&global, SessionScope::Active, &record).expect("write session");

        with_mock_home(
            &global,
            r#"[{ "AssistantTextWithUsage": { "text": "ok", "stop": "end_turn", "usage": { "input_tokens": 50, "output_tokens": 5, "cached_tokens": 30 } } }]"#,
            run_turn(RunTurnArgs {
                project_notes: None,
                session_id: record.session_id.clone(),
                run_id: "run_cached".into(),
                prompt: "go".into(),
                operator_skills: Vec::new(),
            }),
        )
        .await
        .expect("turn completes");

        let (after, _) = read_session(&global, &record.session_id).expect("read session");
        assert_eq!(after.total_tokens_cached, 30);
        assert_eq!(after.runs[0].total_tokens_cached, 30);
    }

    /// I-1 (transcript fidelity plan 1, whole-branch review): compaction
    /// rewrites `message_history` in place with no transcript of its own
    /// that reconstructs to the summarized result (the CLI `compact`
    /// command writes no transcript at all), so `history_source_transcript`
    /// must be cleared whenever compaction actually fires — regardless of
    /// what it pointed at beforehand — and the next turn must seed inline.
    #[tokio::test]
    async fn compact_clears_history_source_transcript_and_next_turn_seeds_inline() {
        let _guard = crate::test_support::ENV_LOCK.lock().await;
        let tmp = tempfile::TempDir::new().expect("tmpdir");
        let global = tmp.path().join("global");
        std::fs::create_dir_all(&global).expect("create global dir");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace dir");

        let mut record = test_session_record();
        record.session_id = "ses_compact_seed01".into();
        record.status = SessionStatus::Idle;
        record.workspace_path = workspace;
        record.project_root = None;
        record.repo_ref = None;
        record.issue_ref = None;
        record.target = None;
        record.workspace_strategy = None;
        record.transcripts_dir = global
            .join("sessions")
            .join(&record.session_id)
            .join("transcripts");
        std::fs::create_dir_all(&record.transcripts_dir).expect("create transcripts dir");

        // Dense history (~6k tokens) that compacts under an 8,000-token
        // window in one capped summariser pass — same recipe as
        // `rupu_agent::runner::tests::compact_messages_returns_outcome_with_mock_provider`.
        let dense_chunk = "x".repeat(1000);
        let mut history = vec![Message::user(&format!("task: {dense_chunk}"))];
        for i in 0..5 {
            history.push(Message::assistant(&format!("assistant {i}: {dense_chunk}")));
            history.push(Message::user(&format!("user {i}: {dense_chunk}")));
        }
        record.message_history = history;
        record.compact_at_percent = Some(80);
        record.context_window_tokens = None;
        record.active_run_id = None;
        record.active_transcript_path = None;
        record.active_pid = None;
        record.worker_pid = None;
        record.last_run_id = None;
        record.last_transcript_path = None;
        record.runs = Vec::new();
        // Seed a fake prior reference to prove compaction clears it
        // unconditionally, regardless of what it held beforehand.
        let fake_prior_transcript = record.transcripts_dir.join("run_prior.jsonl");
        std::fs::write(&fake_prior_transcript, b"").expect("touch fake transcript");
        record.history_source_transcript = Some(fake_prior_transcript);
        write_session(&global, SessionScope::Active, &record).expect("write session");

        let old_home = std::env::var_os("RUPU_HOME");
        std::env::set_var("RUPU_HOME", &global);
        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "AssistantText": { "text": "Summary of prior work.", "stop": "end_turn", "input_tokens": 500, "output_tokens": 10 } }]"#,
        );

        let compact_result = compact(&record.session_id, Some(8_000), None).await;
        compact_result.expect("compact completes");

        let (after_compact, _) =
            read_session(&global, &record.session_id).expect("read session after compact");
        assert!(
            after_compact.history_source_transcript.is_none(),
            "compaction must clear history_source_transcript, got {:?}",
            after_compact.history_source_transcript
        );
        assert!(
            after_compact.message_history.len() < record.message_history.len(),
            "compaction must actually have fired (summarized some messages away): {} -> {}",
            record.message_history.len(),
            after_compact.message_history.len()
        );

        let transcript_next = record.transcripts_dir.join("run_after_compact.jsonl");
        std::env::set_var(
            "RUPU_MOCK_PROVIDER_SCRIPT",
            r#"[{ "AssistantText": { "text": "ack", "stop": "end_turn" } }]"#,
        );
        let turn = run_turn(RunTurnArgs {
            project_notes: None,
            session_id: record.session_id.clone(),
            run_id: "run_after_compact".into(),
            prompt: "post-compact prompt".into(),
            operator_skills: Vec::new(),
        })
        .await;

        std::env::remove_var("RUPU_MOCK_PROVIDER_SCRIPT");
        match old_home {
            Some(v) => std::env::set_var("RUPU_HOME", v),
            None => std::env::remove_var("RUPU_HOME"),
        }

        turn.expect("post-compact turn completes");

        let events: Vec<TranscriptEvent> = JsonlReader::iter(&transcript_next)
            .expect("open post-compact transcript")
            .filter_map(Result::ok)
            .collect();
        let (source_transcript, messages) = events
            .iter()
            .find_map(|e| match e {
                TranscriptEvent::Seed {
                    source_transcript,
                    messages,
                    ..
                } => Some((source_transcript.clone(), messages.clone())),
                _ => None,
            })
            .expect("post-compact transcript must contain a Seed event");
        assert_eq!(
            source_transcript, None,
            "the turn right after compaction must seed inline — there is no transcript that \
             reconstructs to the summarized history"
        );
        assert!(
            messages.is_some(),
            "an inline seed must carry the actual messages"
        );

        let full = rupu_agent::replay::reconstruct_transcript(&transcript_next)
            .expect("post-compact transcript reconstructs cleanly");
        // The compacted history ends on a user turn, so the new prompt joins
        // it as an extra text block (the role-alternation rule in
        // `runner::push_user_turn`) instead of following it as a second
        // consecutive user message.
        let mut expected = after_compact.message_history.clone();
        let trailing = expected.last_mut().expect("compacted history is not empty");
        assert_eq!(
            trailing.role,
            rupu_providers::types::Role::User,
            "this scenario must exercise the merge: compacted history ends on a user turn"
        );
        trailing
            .content
            .push(rupu_providers::types::ContentBlock::Text {
                text: "post-compact prompt".to_string(),
            });
        expected.push(Message::assistant("ack"));
        assert_eq!(
            serde_json::to_value(&full).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "replay must reproduce exactly the post-compaction history plus the new turn"
        );
    }

    #[test]
    fn transcript_event_lines_focused_summarizes_read_file_tool_call() {
        let event = TranscriptEvent::ToolCall {
            call_id: "call_123".into(),
            tool: "read_file".into(),
            input: serde_json::json!({"path": ".git/logs/refs/heads/storefront/issue-19"}),
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Focused),
        );
        let lines = transcript_event_lines(&event, LiveViewMode::Focused, &prefs);
        assert_eq!(lines.len(), 1);
        assert!(lines[0]
            .text
            .contains(".git/logs/refs/heads/storefront/issue-19"));
        assert!(!lines[0].text.contains("{\"path\""));
    }

    #[test]
    fn transcript_event_lines_full_expands_tool_call_payload() {
        let event = TranscriptEvent::ToolCall {
            call_id: "call_123".into(),
            tool: "read_file".into(),
            input: serde_json::json!({"path": ".git/logs/refs/heads/storefront/issue-19"}),
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Full),
        );
        let lines = transcript_event_lines(&event, LiveViewMode::Full, &prefs);
        assert!(lines.len() > 1);
        assert!(lines[0]
            .text
            .contains(".git/logs/refs/heads/storefront/issue-19"));
        assert!(lines.iter().skip(1).any(|line| line.text.contains("path:")));
    }

    fn fresh_completion_state() -> SessionInteractiveState {
        SessionInteractiveState::new(
            PathBuf::from("/tmp/repo/.rupu/transcripts/run_live123.jsonl"),
            Some("run_live123".into()),
            LiveViewMode::Compact,
        )
    }

    fn press(
        state: &mut SessionInteractiveState,
        session: &SessionRecord,
        prefs: &UiPrefs,
        code: KeyCode,
    ) -> AttachControl {
        handle_session_live_keypress(
            Path::new("/tmp/repo"),
            session,
            state,
            prefs,
            KeyEvent::new(code, KeyModifiers::NONE),
        )
        .expect("keypress handled")
    }

    fn typing_session() -> (SessionRecord, UiPrefs, SessionInteractiveState) {
        let session = SessionRecord {
            status: SessionStatus::Running,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = fresh_completion_state();
        state.prompt_active = true;
        state.input_buffer.push('/');
        (session, prefs, state)
    }

    #[test]
    fn slash_completion_filters_by_prefix() {
        let all = slash_completion_candidates("");
        assert_eq!(all.len(), SLASH_COMMANDS.len());

        let h = slash_completion_candidates("h");
        let names: Vec<&str> = h.iter().map(|&i| SLASH_COMMANDS[i].name).collect();
        assert_eq!(names, vec!["help", "history"]);

        assert!(slash_completion_candidates("zz").is_empty());
    }

    #[test]
    fn slash_completion_query_closes_when_user_types_argument() {
        assert_eq!(slash_completion_query("/h"), Some("h".into()));
        assert_eq!(slash_completion_query("/"), Some(String::new()));
        assert_eq!(slash_completion_query("/workflow "), None);
        assert_eq!(slash_completion_query("/workflow show"), None);
        assert_eq!(slash_completion_query("no slash"), None);
    }

    #[test]
    fn slash_completion_tab_opens_popup_when_buffer_starts_with_slash() {
        let (session, prefs, mut state) = typing_session();
        press(&mut state, &session, &prefs, KeyCode::Tab);
        let c = state.completion.as_ref().expect("popup opened");
        assert_eq!(c.query, "");
        assert_eq!(c.candidates.len(), SLASH_COMMANDS.len());
        assert_eq!(c.index, 0);
    }

    #[test]
    fn slash_completion_tab_does_not_open_without_slash() {
        let (session, prefs, mut state) = typing_session();
        state.input_buffer.clear();
        state.input_buffer.push('x');
        press(&mut state, &session, &prefs, KeyCode::Tab);
        assert!(state.completion.is_none());
    }

    #[test]
    fn slash_completion_tab_advances_and_wraps() {
        let (session, prefs, mut state) = typing_session();
        press(&mut state, &session, &prefs, KeyCode::Tab);
        let total = state.completion.as_ref().unwrap().candidates.len();
        for _ in 0..total - 1 {
            press(&mut state, &session, &prefs, KeyCode::Tab);
        }
        assert_eq!(state.completion.as_ref().unwrap().index, total - 1);
        press(&mut state, &session, &prefs, KeyCode::Tab);
        assert_eq!(state.completion.as_ref().unwrap().index, 0);
    }

    #[test]
    fn slash_completion_up_decrements_and_wraps() {
        let (session, prefs, mut state) = typing_session();
        press(&mut state, &session, &prefs, KeyCode::Tab);
        let total = state.completion.as_ref().unwrap().candidates.len();
        press(&mut state, &session, &prefs, KeyCode::Up);
        assert_eq!(state.completion.as_ref().unwrap().index, total - 1);
        press(&mut state, &session, &prefs, KeyCode::Up);
        assert_eq!(state.completion.as_ref().unwrap().index, total - 2);
    }

    #[test]
    fn slash_completion_enter_accepts_builtin_without_trailing_space() {
        let (session, prefs, mut state) = typing_session();
        state.input_buffer.push('h');
        slash_completion_open(&mut state);
        // /h matches help, history — highlight help (index 0).
        let control = press(&mut state, &session, &prefs, KeyCode::Enter);
        assert!(matches!(control, AttachControl::Continue));
        assert!(state.completion.is_none());
        assert_eq!(state.input_buffer, "/help");
        // The buffer is now ready for the *next* Enter to dispatch.
        assert!(state.prompt_active);
    }

    #[test]
    fn slash_completion_enter_accepts_routed_with_trailing_space() {
        let (session, prefs, mut state) = typing_session();
        state.input_buffer.push('w');
        slash_completion_open(&mut state);
        // /w matches only `workflow` (routed).
        let control = press(&mut state, &session, &prefs, KeyCode::Enter);
        assert!(matches!(control, AttachControl::Continue));
        assert!(state.completion.is_none());
        assert_eq!(state.input_buffer, "/workflow ");
    }

    #[test]
    fn slash_completion_esc_closes_without_changes() {
        let (session, prefs, mut state) = typing_session();
        state.input_buffer.push('h');
        slash_completion_open(&mut state);
        let before = state.input_buffer.clone();
        press(&mut state, &session, &prefs, KeyCode::Esc);
        assert!(state.completion.is_none());
        assert_eq!(state.input_buffer, before);
    }

    #[test]
    fn slash_completion_typing_refilters() {
        let (session, prefs, mut state) = typing_session();
        press(&mut state, &session, &prefs, KeyCode::Tab);
        // Popup open with all commands. Type 'h' -> only help, history remain.
        press(&mut state, &session, &prefs, KeyCode::Char('h'));
        let c = state.completion.as_ref().expect("popup still open");
        assert_eq!(c.query, "h");
        let names: Vec<&str> = c
            .candidates
            .iter()
            .map(|&i| SLASH_COMMANDS[i].name)
            .collect();
        assert_eq!(names, vec!["help", "history"]);
        // Backspace -> popup returns to full list.
        press(&mut state, &session, &prefs, KeyCode::Backspace);
        let c = state.completion.as_ref().expect("popup still open");
        assert_eq!(c.query, "");
        assert_eq!(c.candidates.len(), SLASH_COMMANDS.len());
    }

    #[test]
    fn slash_completion_closes_when_buffer_loses_slash() {
        let (session, prefs, mut state) = typing_session();
        press(&mut state, &session, &prefs, KeyCode::Tab);
        assert!(state.completion.is_some());
        press(&mut state, &session, &prefs, KeyCode::Backspace);
        assert!(state.completion.is_none());
        assert!(state.input_buffer.is_empty());
    }

    #[test]
    fn slash_completion_closes_when_no_candidates_match() {
        let (session, prefs, mut state) = typing_session();
        press(&mut state, &session, &prefs, KeyCode::Tab);
        // /z matches nothing — popup should close.
        press(&mut state, &session, &prefs, KeyCode::Char('z'));
        assert!(state.completion.is_none());
        assert_eq!(state.input_buffer, "/z");
    }

    #[test]
    fn slash_completion_rows_render_with_marker_above_prompt() {
        let session = SessionRecord {
            status: SessionStatus::Running,
            ..test_session_record()
        };
        let prefs = UiPrefs::resolve(
            &rupu_config::UiConfig::default(),
            false,
            None,
            None,
            Some(LiveViewMode::Compact),
        );
        let mut state = fresh_completion_state();
        state.prompt_active = true;
        state.input_buffer.push('/');
        state.input_buffer.push('h');
        slash_completion_open(&mut state);
        let rows = build_session_screen_rows_for_size(&session, &mut state, &prefs, 120, 20);
        let plain: Vec<String> = rows.iter().map(|row| strip_ansi(row)).collect();

        let help_idx = plain
            .iter()
            .position(|row| row.starts_with("▸ /help"))
            .expect("help row highlighted");
        let history_idx = plain
            .iter()
            .position(|row| row.trim_start().starts_with("/history"))
            .expect("history row");
        let prompt_idx = plain
            .iter()
            .position(|row| row.contains("issue-reader"))
            .expect("prompt row");
        assert!(help_idx < prompt_idx);
        assert!(history_idx < prompt_idx);
        // Help is selected (▸), history is not.
        assert!(!plain[history_idx].starts_with("▸"));
    }

    #[test]
    fn slash_completion_catalog_round_trips_through_parser() {
        for cmd in SLASH_COMMANDS {
            let typed = if cmd.routed {
                format!("/{} list", cmd.name)
            } else {
                format!("/{}", cmd.name)
            };
            assert!(
                parse_attach_command(&typed).is_some(),
                "catalog entry `/{}` should parse",
                cmd.name
            );
        }
    }

    fn write_test_session(global: &std::path::Path, scope: SessionScope, id: &str) {
        let mut record = test_session_record();
        record.session_id = id.to_string();
        let dir = session_dir(global, scope, id);
        std::fs::create_dir_all(&dir).expect("create session dir");
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_vec(&record).expect("serialize"),
        )
        .expect("write session.json");
    }

    #[test]
    fn read_session_resolves_a_crew_codename_to_the_most_recent() {
        let tmp = assert_fs::TempDir::new().expect("tempdir");
        let global = tmp.path();
        for (id, days) in [("ses_old", 5), ("ses_new", 1)] {
            let mut record = test_session_record();
            record.session_id = id.to_string();
            record.codename = Some("jade-reef/numbat".into());
            record.created_at = chrono::Utc::now() - chrono::Duration::days(days);
            let dir = session_dir(global, SessionScope::Active, id);
            std::fs::create_dir_all(&dir).expect("create session dir");
            std::fs::write(
                dir.join("session.json"),
                serde_json::to_vec(&record).unwrap(),
            )
            .expect("write");
        }
        let (rec, _) = read_session(global, "jade-reef").expect("resolves");
        assert_eq!(rec.session_id, "ses_new");
        let (rec, _) = read_session(global, "jade-reef/numbat").expect("resolves");
        assert_eq!(rec.session_id, "ses_new");
    }

    #[test]
    fn read_session_resolves_a_compact_fragment() {
        let tmp = assert_fs::TempDir::new().expect("tempdir");
        let global = tmp.path();
        let id = "ses_01KWA7HTYEDX0ACG93ZW26FG3M";
        write_test_session(global, SessionScope::Active, id);

        let compact = crate::output::ids::compact_id(id);
        let (record, scope) = read_session(global, &compact).expect("resolves");
        assert_eq!(record.session_id, id);
        assert_eq!(scope, SessionScope::Active);
    }

    #[test]
    fn read_session_resolves_a_bare_suffix() {
        let tmp = assert_fs::TempDir::new().expect("tempdir");
        let global = tmp.path();
        let id = "ses_01KWA7HTYEDX0ACG93ZW26FG3M";
        write_test_session(global, SessionScope::Active, id);

        let (record, _) = read_session(global, "26FG3M").expect("resolves");
        assert_eq!(record.session_id, id);
    }

    #[test]
    fn read_session_finds_archived_sessions() {
        let tmp = assert_fs::TempDir::new().expect("tempdir");
        let global = tmp.path();
        let id = "ses_01KWA7HTYEDX0ACG93ZW26FG3M";
        write_test_session(global, SessionScope::Archived, id);

        let (record, scope) = read_session(global, "26FG3M").expect("resolves");
        assert_eq!(record.session_id, id);
        assert_eq!(scope, SessionScope::Archived);
    }

    #[test]
    fn read_session_errors_on_ambiguous_fragment_listing_scopes() {
        // A fragment matching one record per scope must not silently
        // prefer Active.
        let tmp = assert_fs::TempDir::new().expect("tempdir");
        let global = tmp.path();
        let active = "ses_01KWA7HTYEDX0ACG93ZW26FG3M";
        let archived = "ses_01KWA8RA3NE9J88X6DHSH76AC8";
        write_test_session(global, SessionScope::Active, active);
        write_test_session(global, SessionScope::Archived, archived);

        let err = read_session(global, "ses_01KWA").expect_err("ambiguous");
        let msg = err.to_string();
        assert!(msg.contains("ambiguous"), "got: {msg}");
        assert!(msg.contains(active), "got: {msg}");
        assert!(msg.contains(archived), "got: {msg}");
        assert!(msg.contains("active"), "got: {msg}");
        assert!(msg.contains("archived"), "got: {msg}");
    }

    #[test]
    fn read_session_still_accepts_a_full_id() {
        let tmp = assert_fs::TempDir::new().expect("tempdir");
        let global = tmp.path();
        let id = "ses_01KWA7HTYEDX0ACG93ZW26FG3M";
        write_test_session(global, SessionScope::Active, id);

        let (record, _) = read_session(global, id).expect("resolves");
        assert_eq!(record.session_id, id);
    }

    #[test]
    fn read_session_reports_unknown_fragment() {
        let tmp = assert_fs::TempDir::new().expect("tempdir");
        let err = read_session(tmp.path(), "zzzzzz").expect_err("unknown");
        assert!(err.to_string().contains("unknown session"));
    }

    #[allow(clippy::too_many_arguments)]
    fn session_list_row_for_test(
        session_id: &str,
        agent: &str,
        scope: &str,
        status: &str,
        target: Option<&str>,
        active_run_id: Option<&str>,
        updated_at: &str,
    ) -> SessionListRow {
        SessionListRow {
            session_id: session_id.to_string(),
            codename: "cobalt-harbor/heron".to_string(),
            agent: agent.to_string(),
            scope: scope.to_string(),
            status: status.to_string(),
            target: target.map(str::to_string),
            active_run_id: active_run_id.map(str::to_string),
            updated_at: updated_at.to_string(),
            archived_at: None,
            customer: Some(rupu_cp::customers::RowCustomer::default()),
        }
    }

    fn test_prefs() -> UiPrefs {
        let cfg = rupu_config::UiConfig::default();
        UiPrefs::resolve(&cfg, true, None, None, None)
    }

    /// `--format json` rows always carry `customer` (`null` = none) and
    /// `customer_derived` — what an SSH coordinator filters by.
    #[test]
    fn session_list_json_rows_carry_the_customer_keys() {
        let mut row = session_list_row_for_test(
            "s1",
            "reviewer",
            "active",
            "idle",
            None,
            None,
            "2026-07-30T13:00:00Z",
        );
        let v = serde_json::to_value(&row).unwrap();
        assert!(v.as_object().unwrap().contains_key("customer"));
        assert!(v["customer"].is_null());
        assert_eq!(v["customer_derived"], false);
        row.customer = Some(rupu_cp::customers::RowCustomer {
            customer: Some("acme".into()),
            customer_derived: false,
        });
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["customer"], "acme");
        // Unattributable (its assignment could not be read): no keys at all.
        row.customer = None;
        let v = serde_json::to_value(&row).unwrap();
        assert!(!v.as_object().unwrap().contains_key("customer"));
        assert!(!v.as_object().unwrap().contains_key("customer_derived"));
    }

    fn test_now() -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 7, 30, 12, 0, 0).unwrap()
    }

    #[test]
    fn session_list_table_compacts_ids_and_drops_empty_columns() {
        let report = SessionListReport {
            kind: "session_list",
            version: 1,
            rows: vec![session_list_row_for_test(
                "ses_01KWA7HTYEDX0ACG93ZW26FG3M",
                "oracle-assessor",
                "active",
                "failed",
                None,
                None,
                "2026-07-16T22:23:19.165766+00:00",
            )],
        };
        let prefs = test_prefs();
        let out = render_session_list_table(&report, &prefs, test_now());

        assert!(out.contains("ses_01KWA7HT…FG3M"), "got: {out}");
        assert!(
            !out.contains("ses_01KWA7HTYEDX0ACG93ZW26FG3M"),
            "full id leaked into a cell: {out}"
        );
        assert!(out.contains("✗ failed"), "got: {out}");
        assert!(!out.contains("TARGET"), "empty TARGET survived: {out}");
        assert!(!out.contains("RUN"), "empty RUN survived: {out}");
        assert!(out.contains("1 session"), "summary missing: {out}");
        assert!(
            !out.contains("2026-07-16T22:23:19"),
            "raw ISO timestamp in a cell: {out}"
        );
    }

    #[test]
    fn session_list_survives_an_unparseable_timestamp() {
        let report = SessionListReport {
            kind: "session_list",
            version: 1,
            rows: vec![session_list_row_for_test(
                "ses_01KWA7HTYEDX0ACG93ZW26FG3M",
                "oracle-assessor",
                "active",
                "failed",
                None,
                None,
                "not-a-timestamp",
            )],
        };
        let prefs = test_prefs();
        let out = render_session_list_table(&report, &prefs, test_now());
        assert!(out.contains("not-a-timestamp"), "row was dropped: {out}");
    }
}

#[cfg(test)]
#[path = "session_skill_preset_tests.rs"]
mod session_skill_preset_tests;

#[cfg(unix)]
#[path = "session_exact_agent.rs"]
mod session_exact_agent;
